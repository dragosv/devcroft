//! Projects [`CompiledPolicy`] into the `nono` library's `CapabilitySet` —
//! the process tier's self-restriction target (`use-nono-library` task
//! group 2) — via an intermediate [`CapabilityPlan`], because of two real
//! differences from own-policy-baseline's now-removed `to_nono_profile`
//! JSON projection, both forced by the library's own API rather than
//! chosen:
//!
//! - `allow_path`/`allow_file` require an absolute, *existing*,
//!   canonicalizable path — nono-cli's profile reader tolerated a
//!   `~`/project-relative form and a nonexistent path (silently dropping
//!   the grant, confirmed live via `why.rs`'s old `expand_home` module
//!   doc). This module resolves against `project_root`/`$HOME` and skips
//!   (never errors on) a grant that doesn't exist on this host — the same
//!   leniency `KEEPER_SYSTEM_READ`'s multiarch triplets already depend on
//!   (only one of `/lib/x86_64-linux-gnu` / `/lib/aarch64-linux-gnu`
//!   exists on a given host).
//! - There is no deny primitive at this layer at all. Landlock is purely
//!   additive; verified live that `nono-cli` itself refuses to start
//!   rather than attempt a deny nested inside a broader allow ("Landlock
//!   deny-overlap is not enforceable on Linux"). So `filesystem_deny`
//!   entries are never passed to the library — anything not explicitly
//!   granted is denied by Landlock's own default — and this module's one
//!   real job on the deny side is catching the overlap case at compile
//!   time instead of producing a sandbox with a silent hole in it.
//!
//! [`CapabilityPlan`] exists as its own type, separate from
//! [`CompiledPolicy`], because `up` computes the plan host-side (to
//! validate it — deny-overlap detection, task 2 above — before spawning
//! anything) but the *keeper* is the process that must actually build the
//! `CapabilitySet` and apply it to itself, across an exec boundary
//! (lifecycle spec: "The keeper restricts itself with no intermediate
//! process"). `CompiledPolicy` can't cross that boundary directly — its
//! `Origin` values carry `&'static str`, which has no `Deserialize` impl,
//! and origins exist for `policy --render`/`why` (host-side, run fresh
//! from the manifest each time) rather than for enforcement. `CapabilityPlan`
//! is the plain-value subset the keeper actually needs, serialized once
//! by `up` and handed down as an environment variable the same way the SSH
//! key material already crosses this boundary.

use super::{CompiledPolicy, DEVCROFT_DATA_DIR, Origin, SENSITIVE_PATHS};
use crate::paths::is_within;
use nono::{AccessMode, CapabilitySet, NetworkMode, NonoError, SignalMode};
use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Path, PathBuf};

/// The plain-value subset of [`CompiledPolicy`] the keeper needs to
/// restrict itself — see the module doc for why this exists separately.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityPlan {
    pub filesystem_allow: Vec<String>,
    pub filesystem_read: Vec<String>,
    /// Read-only paths granted as data only, without execute permission on
    /// macOS (`add-pixi-macos-sdkroot`, `Origin::HostMacosSdk`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub filesystem_read_noexec: Vec<String>,
    pub filesystem_deny: Vec<String>,
    /// See [`CompiledPolicy::local_temp`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_temp: Option<String>,
    /// See [`CompiledPolicy::filesystem_write_deny`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub filesystem_write_deny: Vec<String>,
    /// See [`CompiledPolicy::filesystem_write_except`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub filesystem_write_except: Vec<String>,
    /// See [`CompiledPolicy::filesystem_metadata`]. Skipped when empty, so a
    /// Linux `profile.json` serializes as before, and defaulted, so one
    /// written before the field existed still deserializes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub filesystem_metadata: Vec<String>,
    /// Masked files (`devcroft.toml`, `.devcroft/checkout-id`) inaccessible
    /// for read, write, exec, unlink, rename, or link (`add-manifest-approval` D9).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub filesystem_mask: Vec<String>,
    /// Untrusted Git configuration/hooks/commands protected read-only
    /// (`add-manifest-approval` D11).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub filesystem_readonly_protect: Vec<String>,
    pub network_block: bool,
    pub network_ports: Vec<u16>,
    /// See [`CompiledPolicy::network_loopback_any`]. Skipped when false, so
    /// a `profile.json` without the key is byte-identical to one written
    /// before it existed, and an old one still deserializes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub network_loopback_any: bool,
    /// See [`CompiledPolicy::network_proxy_port`]'s doc — `Some` only when
    /// `up` actually started the egress proxy for this sandbox.
    pub network_proxy_port: Option<u16>,
    /// See [`CompiledPolicy::unix_socket_bind`]. `#[serde(default)]` so a
    /// `profile.json` written before this field existed still deserializes
    /// — `down`/`status` read those back for sandboxes started by an older
    /// build.
    #[serde(default)]
    pub unix_socket_bind: Vec<String>,
    /// See [`CompiledPolicy::mach_lookup_deny`]. Skipped when empty, so
    /// every plan but materialization's serializes as before.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mach_lookup_deny: Vec<String>,
    /// See [`CompiledPolicy::mach_lookup_allow`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mach_lookup_allow: Vec<String>,
    pub signal_mode: String,
}

/// One resolved filesystem grant: a real, canonical, existing path and
/// the access mode it was granted with. What
/// [`CapabilityPlan::resolved_grants`] hands back — see that method's
/// doc for why this exists as its own type rather than reusing
/// `nono`'s.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedGrant {
    pub path: PathBuf,
    pub mode: AccessMode,
}

/// A grant that would hand package-manager authority to whatever runs under
/// it (`sandbox-provisioning` P2a/P2b; `workspace-isolation` for fleet).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PackageManagerAuthority {
    /// The grant contains the Nix daemon's socket.
    DaemonSocket { grant: PathBuf },
    /// The grant makes the Nix store, or part of it, writable.
    WritableStore { grant: PathBuf },
}

/// The first resolved grant that would put the Nix daemon socket, or a
/// writable store, in reach of the sandbox. The mount view holds exactly the
/// grants, so a grant is the only way either arrives; checked on resolved
/// grants, so a symlink naming `/nix/var` counts as the path it names.
/// Measured (2026-11-05): a manifest granting `/nix/var/nix/daemon-socket`
/// read let a devenv `enterShell` query the daemon from inside provisioning.
pub fn package_manager_authority(grants: &[ResolvedGrant]) -> Option<PackageManagerAuthority> {
    let socket = Path::new(crate::provider::NIX_DAEMON_SOCKET);
    let store = Path::new("/nix/store");
    grants.iter().find_map(|g| {
        if socket.starts_with(&g.path) {
            Some(PackageManagerAuthority::DaemonSocket {
                grant: g.path.clone(),
            })
        } else if g.mode == AccessMode::ReadWrite
            && (g.path.starts_with(store) || store.starts_with(&g.path))
        {
            Some(PackageManagerAuthority::WritableStore {
                grant: g.path.clone(),
            })
        } else {
            None
        }
    })
}

/// A writable alias of a shared provider store cannot be canceled by adding a
/// read grant. Use the same resolved paths the enforcement plan consumes.
pub fn artifact_store_write_overlap(grants: &[ResolvedGrant]) -> Option<(PathBuf, PathBuf)> {
    let store = crate::provider::artifacts::artifacts_root().ok()?;
    write_overlap(grants, store)
}

fn write_overlap(grants: &[ResolvedGrant], store: PathBuf) -> Option<(PathBuf, PathBuf)> {
    grants
        .iter()
        .find(|g| {
            g.mode == AccessMode::ReadWrite
                && (g.path.starts_with(&store) || store.starts_with(&g.path))
        })
        .map(|g| (g.path.clone(), store))
}

impl CompiledPolicy {
    /// Drop this compiled policy's origin annotations, keeping only what
    /// the keeper needs to actually restrict itself.
    pub fn to_capability_plan(&self) -> CapabilityPlan {
        CapabilityPlan {
            filesystem_allow: self
                .filesystem_allow
                .iter()
                .map(|a| a.value.clone())
                .collect(),
            filesystem_read: self
                .filesystem_read
                .iter()
                .filter(|a| a.origin.is_executable())
                .map(|a| a.value.clone())
                .collect(),
            filesystem_read_noexec: self
                .filesystem_read
                .iter()
                .filter(|a| !a.origin.is_executable())
                .map(|a| a.value.clone())
                .collect(),
            filesystem_deny: self
                .filesystem_deny
                .iter()
                .map(|a| a.value.clone())
                .collect(),
            local_temp: self.local_temp.clone(),
            filesystem_write_deny: self
                .filesystem_write_deny
                .iter()
                .map(|a| a.value.clone())
                .collect(),
            filesystem_write_except: self
                .filesystem_write_except
                .iter()
                .map(|a| a.value.clone())
                .collect(),
            filesystem_metadata: self
                .filesystem_metadata
                .iter()
                .map(|a| a.value.clone())
                .collect(),
            filesystem_mask: self
                .filesystem_mask
                .iter()
                .map(|a| a.value.clone())
                .collect(),
            filesystem_readonly_protect: self
                .filesystem_readonly_protect
                .iter()
                .map(|a| a.value.clone())
                .collect(),
            network_block: self.network_block,
            network_ports: self.network_ports.iter().map(|p| p.value).collect(),
            network_loopback_any: self.network_loopback_any,
            network_proxy_port: self.network_proxy_port,
            unix_socket_bind: self
                .unix_socket_bind
                .iter()
                .map(|a| a.value.clone())
                .collect(),
            mach_lookup_deny: self
                .mach_lookup_deny
                .iter()
                .map(|a| a.value.clone())
                .collect(),
            mach_lookup_allow: self
                .mach_lookup_allow
                .iter()
                .map(|a| a.value.clone())
                .collect(),
            signal_mode: self.signal_mode.to_string(),
        }
    }
}

#[derive(Debug)]
pub enum CapabilitySetError {
    /// A `filesystem.deny` rule falls inside or overlaps an allow/read grant.
    /// Landlock cannot express this — see the module doc — so it is a
    /// compile-time error rather than a silently-ineffective deny.
    DenyOverlapsAllow { deny: String, allow: String },
    /// `canonicalize()` failed on a path `resolved.exists()` had just
    /// confirmed exists — a permission error on an intermediate
    /// directory, or a TOCTOU race with something removing it. Rare
    /// enough that a plain `io::Error` is honest about it rather than
    /// forcing a fabricated `NonoError` variant onto a failure that never
    /// reaches the library at all.
    Canonicalize { value: String, source: io::Error },
    /// Building a capability for a granted path failed for a reason other
    /// than "it doesn't exist" (e.g. it resolved to a file where a
    /// directory was expected).
    Backend(NonoError),
}

impl std::fmt::Display for CapabilitySetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CapabilitySetError::DenyOverlapsAllow { deny, allow } => write!(
                f,
                "'{deny}' is denied but overlaps grant '{allow}' — Landlock cannot enforce a deny \
                 overlapping an allow"
            ),
            CapabilitySetError::Canonicalize { value, source } => {
                write!(f, "resolving the real path of '{value}': {source}")
            }
            CapabilitySetError::Backend(e) => write!(f, "{e}"),
        }
    }
}

/// Which error layer owns an [`EffectiveGrantOverlap`] (`remove-manifest-filesystem` D11).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlapLayer {
    Config,
    Provider,
    Backend,
}

/// A composed filesystem grant whose canonical path equals, contains, or lies
/// inside a baseline-denied path (`remove-manifest-filesystem` D11).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveGrantOverlap {
    pub grant: String,
    pub canonical: PathBuf,
    pub origin: Origin,
    pub denied: String,
}

impl EffectiveGrantOverlap {
    pub fn layer(&self) -> OverlapLayer {
        match self.origin {
            Origin::Workspace => OverlapLayer::Config,
            Origin::Provider(_) | Origin::TrustStore | Origin::Tools(_) | Origin::HostMacosSdk => {
                OverlapLayer::Provider
            }
            _ => OverlapLayer::Backend,
        }
    }
}

impl std::fmt::Display for EffectiveGrantOverlap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "grant `{}` (canonical {}, origin `{}`) overlaps baseline-denied path `{}`",
            self.grant,
            self.canonical.display(),
            self.origin,
            self.denied
        )
    }
}

/// A project root that equals, contains, or lies inside a baseline-denied
/// path (`remove-manifest-filesystem` D3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaselineOverlapError {
    pub root: PathBuf,
    pub denied: String,
    pub denied_canonical: PathBuf,
}

impl std::fmt::Display for BaselineOverlapError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "project root {} overlaps baseline-denied path `{}` ({})",
            self.root.display(),
            self.denied,
            self.denied_canonical.display()
        )
    }
}

impl std::error::Error for BaselineOverlapError {}

/// Canonicalize `path`'s deepest existing ancestor (following dangling
/// symlinks up to 40 hops) and append the remaining non-existent components
/// (`remove-manifest-filesystem` D3/D11).
pub fn resolve_canonical_or_ancestor(path: &Path) -> io::Result<PathBuf> {
    resolve_canonical_depth(path, 0)
}

fn resolve_canonical_depth(path: &Path, depth: usize) -> io::Result<PathBuf> {
    const MAX_SYMLINK_DEPTH: usize = 40;
    let mut ancestor = path;
    let mut missing = Vec::new();
    while !ancestor.exists()
        && !ancestor
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_symlink())
    {
        let Some(name) = ancestor.file_name() else {
            break;
        };
        missing.push(name.to_owned());
        let Some(parent) = ancestor.parent() else {
            break;
        };
        ancestor = parent;
    }
    let mut real = if ancestor.as_os_str().is_empty() {
        PathBuf::new()
    } else if let Ok(canon) = ancestor.canonicalize() {
        canon
    } else if ancestor
        .symlink_metadata()
        .is_ok_and(|m| m.file_type().is_symlink())
        && depth < MAX_SYMLINK_DEPTH
    {
        let target = std::fs::read_link(ancestor)?;
        let resolved = if target.is_relative() {
            ancestor.parent().map(|p| p.join(&target)).unwrap_or(target)
        } else {
            target
        };
        resolve_canonical_depth(&resolved, depth + 1)?
    } else {
        return ancestor.canonicalize();
    };
    for part in missing.into_iter().rev() {
        real.push(part);
    }
    Ok(real)
}

fn paths_overlap(a: &Path, b: &Path) -> bool {
    a == b || a.starts_with(b) || b.starts_with(a)
}

fn expand_home_or_path(value: &str, home: Option<&Path>) -> Option<PathBuf> {
    match value {
        "~" => home.map(Path::to_path_buf),
        v => match v.strip_prefix("~/") {
            Some(rest) => home.map(|h| h.join(rest)),
            None if v.starts_with('/') => Some(PathBuf::from(v)),
            None => None,
        },
    }
}

/// Refuses a project root that equals, contains, or lies inside any baseline
/// denial (`DEVCROFT_DATA_DIR` or `SENSITIVE_PATHS`), whether or not that path
/// exists yet (`remove-manifest-filesystem` D3).
pub fn check_project_root_against_baseline_denials(
    project_root: &Path,
) -> Result<(), BaselineOverlapError> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    check_project_root_with_home(project_root, home.as_deref())
}

fn check_project_root_with_home(
    project_root: &Path,
    home: Option<&Path>,
) -> Result<(), BaselineOverlapError> {
    let root_canon =
        resolve_canonical_or_ancestor(project_root).unwrap_or_else(|_| project_root.to_path_buf());
    for denied in std::iter::once(&DEVCROFT_DATA_DIR).chain(SENSITIVE_PATHS.iter()) {
        let Some(expanded) = expand_home_or_path(denied, home) else {
            continue;
        };
        let denied_canon =
            resolve_canonical_or_ancestor(&expanded).unwrap_or_else(|_| expanded.clone());
        if paths_overlap(&root_canon, &denied_canon) {
            return Err(BaselineOverlapError {
                root: root_canon,
                denied: (*denied).to_owned(),
                denied_canonical: denied_canon,
            });
        }
    }
    Ok(())
}

impl CompiledPolicy {
    /// Checks every composed filesystem grant (`filesystem_allow` and
    /// `filesystem_read`) against every rule in `filesystem_deny` by
    /// canonical path components in both directions (`remove-manifest-filesystem` D11).
    pub fn check_effective_grants(&self, project_root: &Path) -> Result<(), EffectiveGrantOverlap> {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        self.check_effective_grants_with_home(project_root, home.as_deref())
    }

    fn check_effective_grants_with_home(
        &self,
        project_root: &Path,
        home: Option<&Path>,
    ) -> Result<(), EffectiveGrantOverlap> {
        let denies: Vec<(&str, PathBuf)> = self
            .filesystem_deny
            .iter()
            .filter_map(|d| {
                let raw = expand_home_or_path(&d.value, home)
                    .unwrap_or_else(|| resolve_with_home(&d.value, project_root, home));
                let canon = resolve_canonical_or_ancestor(&raw).ok()?;
                Some((d.value.as_str(), canon))
            })
            .collect();

        for grant in self.filesystem_allow.iter().chain(&self.filesystem_read) {
            let raw = resolve_with_home(&grant.value, project_root, home);
            let Ok(canon) = resolve_canonical_or_ancestor(&raw) else {
                continue;
            };
            for (denied_str, denied_canon) in &denies {
                if paths_overlap(&canon, denied_canon) {
                    return Err(EffectiveGrantOverlap {
                        grant: grant.value.clone(),
                        canonical: canon,
                        origin: grant.origin.clone(),
                        denied: (*denied_str).to_owned(),
                    });
                }
            }
        }
        Ok(())
    }
}

impl From<NonoError> for CapabilitySetError {
    fn from(e: NonoError) -> Self {
        CapabilitySetError::Backend(e)
    }
}

impl std::error::Error for CapabilitySetError {}

impl CapabilityPlan {
    /// Build the `nono::CapabilitySet` this plan describes, resolving
    /// `~`/project-relative path forms against `project_root` — see the
    /// module doc for why this differs from the (now-removed) JSON
    /// profile projection.
    pub fn to_capability_set(
        &self,
        project_root: &Path,
    ) -> Result<CapabilitySet, CapabilitySetError> {
        check_no_deny_overlaps_allow(self, project_root)?;

        let mut caps = CapabilitySet::new();
        for value in &self.filesystem_allow {
            caps = grant(caps, value, project_root, AccessMode::ReadWrite)?;
        }
        for value in &self.filesystem_read {
            caps = grant(caps, value, project_root, AccessMode::Read)?;
        }
        for value in &self.filesystem_read_noexec {
            caps = grant(caps, value, project_root, AccessMode::Read)?;
        }
        #[cfg(target_os = "macos")]
        {
            caps = scope_exec_to_read_grants(caps, &self.filesystem_read_noexec, project_root)?;
            caps = grant_pty_slaves(caps)?;
            // Before devcroft's own denials, so any of them still wins.
            caps = allow_metadata(caps, &self.filesystem_metadata)?;
            caps = deny_writes(
                caps,
                &self.filesystem_write_deny,
                &self.filesystem_write_except,
            )?;
            caps = protect_local_temp(caps, self.local_temp.as_deref())?;
            caps = deny_masked_files(caps, &self.filesystem_mask)?;
            caps = deny_readonly_protected(caps, &self.filesystem_readonly_protect)?;
            // After everything the library generates, so each rule wins
            // under Seatbelt's last-rule-wins evaluation: the re-allowed
            // names over the library's keychain denial, then the denials,
            // so a name in both stays denied.
            for service in &self.mach_lookup_allow {
                caps = caps.platform_rule(format!(
                    "(allow mach-lookup (global-name \"{}\"))",
                    seatbelt_escape(std::path::Path::new(service))
                ))?;
            }
            for service in &self.mach_lookup_deny {
                caps = caps.platform_rule(format!(
                    "(deny mach-lookup (global-name \"{}\"))",
                    seatbelt_escape(std::path::Path::new(service))
                ))?;
            }
        }
        self.apply_network_and_signal(caps)
    }

    /// The same filesystem grants [`Self::to_capability_set`] would hand to
    /// Landlock, resolved to real, existing, canonicalized paths and their
    /// access mode — but as plain data rather than a `nono::CapabilitySet`.
    ///
    /// This exists so `fleet::mount`'s view construction (`add-mount-
    /// isolation` task group 2) and Landlock's own grants are computed by
    /// the *same* resolution code, not two implementations that could
    /// silently drift. That congruence is the whole safety property the
    /// mount view depends on: a view narrower than what Landlock grants
    /// breaks the sandbox at the first access outside it; a view wider
    /// reintroduces exactly what this change removes (spec: "The view
    /// contains what the sandbox was granted... It SHALL NOT contain
    /// paths the manifest did not grant"). Sharing this resolver is what
    /// makes divergence a compile-time impossibility rather than a
    /// discipline to maintain across two call sites.
    ///
    /// Same tolerance as `to_capability_set`: a grant whose target does
    /// not exist on this host is skipped, not an error (multiarch
    /// `KEEPER_SYSTEM_READ` entries, mainly).
    pub fn resolved_grants(
        &self,
        project_root: &Path,
    ) -> Result<Vec<ResolvedGrant>, CapabilitySetError> {
        check_no_deny_overlaps_allow(self, project_root)?;

        let mut out = Vec::new();
        for value in &self.filesystem_allow {
            if let Some(entry) = resolve_and_validate(value, project_root)? {
                out.push(ResolvedGrant {
                    // The canonical form: the mount view binds real
                    // targets, and a symlink's own name is not one.
                    path: entry.canonical,
                    mode: AccessMode::ReadWrite,
                });
            }
        }
        for value in self
            .filesystem_read
            .iter()
            .chain(&self.filesystem_read_noexec)
        {
            if let Some(entry) = resolve_and_validate(value, project_root)? {
                out.push(ResolvedGrant {
                    path: entry.canonical,
                    mode: AccessMode::Read,
                });
            }
        }
        Ok(out)
    }

    fn apply_network_and_signal(
        &self,
        mut caps: CapabilitySet,
    ) -> Result<CapabilitySet, CapabilitySetError> {
        // `network_proxy_port` takes precedence over the plain block/
        // allow-all binary: it is only ever `Some` when `up` has already
        // started the egress proxy for this manifest's `network.allow`,
        // so the kernel gate here just has to match the process that
        // will actually make per-hostname decisions. See design.md's
        // Open Questions in add-egress-proxy for why `ProxyOnly` (a plain
        // Landlock `NetPort`/Seatbelt rule, confirmed live on this host's
        // ABI V6) is the right primitive rather than the seccomp-notify
        // path `apply_auto` reserves for pre-V4 kernels.
        // `network.loopback = "any"` (`allow-loopback-ephemeral-ports`
        // design.md L1): Landlock's TCP port filter is not installed at all.
        // nono 0.77 leaves `handled_access_net` empty under `AllowAll` with
        // no explicit TCP port lists, measured in that change's group 0.
        // That is safe *only* because the sandbox's own route-less network
        // namespace is the boundary, which `up` verifies before the keeper
        // gets here, refusing the key everywhere it does not hold. Egress
        // still leaves only through the relay to the proxy; this changes
        // which loopback ports the sandbox's own processes may use, nothing
        // else. Per-port rules would be meaningless under it, so none are
        // added.
        if self.network_loopback_any {
            caps = caps.set_network_mode(NetworkMode::AllowAll);
        } else {
            caps = match self.network_proxy_port {
                Some(port) => caps.proxy_only(port),
                None if self.network_block => caps.block_network(),
                None => caps.set_network_mode(NetworkMode::AllowAll),
            };
            for port in &self.network_ports {
                caps = caps.allow_localhost_port(*port);
            }
        }

        // macOS only, and not an oversight elsewhere: Seatbelt classifies
        // AF_UNIX `bind`/`connect` as network operations, so a
        // `network.default = "deny"` sandbox is refused its *own* control
        // sockets without an explicit grant — measured, with the service
        // supervisor unable to create `svc.sock` inside a project
        // root it had full read-write access to. Landlock mediates no
        // AF_UNIX operation at all, so on Linux this would be a no-op rule
        // rather than a missing one.
        //
        // `ConnectBind`, not `Connect`: the sandbox is the process that
        // *creates* these sockets. That mode also tolerates a path that
        // does not exist yet, which is the normal case here — `up` grants
        // the path before anything binds it.
        #[cfg(target_os = "macos")]
        for value in &self.unix_socket_bind {
            // Same tolerance as a filesystem grant whose target is
            // missing: skipped, not fatal. `ConnectBind` needs the
            // *parent* to exist, and a sandbox whose services were never
            // configured has no artifact directory. Cloned rather than
            // moved so the failing case can keep the set built so far —
            // `allow_unix_socket` consumes `self`.
            if let Ok(c) = caps
                .clone()
                .allow_unix_socket(value, nono::UnixSocketMode::ConnectBind)
            {
                caps = c;
            }
        }

        caps = caps.set_signal_mode(match self.signal_mode.as_str() {
            "isolated" => SignalMode::Isolated,
            other => unreachable!("CapabilityPlan::signal_mode has only one value: {other:?}"),
        });

        Ok(caps)
    }
}

/// macOS only: make `execve` obey the read grants, as Landlock already
/// does on Linux.
///
/// Landlock folds execute into the filesystem grants — nono maps
/// `AccessMode::Read` to `ReadFile | ReadDir | Execute` — so on Linux a
/// path nothing granted cannot be executed, and that is the whole of the
/// "host toolchain is denied" property `own-policy-baseline` measured.
/// Seatbelt checks `process-exec` as an operation of its own, and the
/// library's generated profile allows it unconditionally, so on macOS
/// `/usr/bin/gcc` ran inside a sandbox that refused to `stat` it
/// (docs/known-gaps.md, "Host binaries execute on macOS", now closed).
///
/// The library has no typed mode for this (proposed upstream — see
/// docs/nono-process-exec-issue.md), but it does emit `platform_rules`
/// **after** everything it generates, specifically so a targeted deny wins
/// under Seatbelt's last-rule-wins evaluation. So: one blanket deny, then
/// one allow per read grant, in both spellings the library itself emits
/// for `file-read*` (a grant through a symlink such as `/tmp` →
/// `/private/tmp` needs both). Measured: a copy of `/usr/bin/true` inside
/// a granted directory runs; `/bin/sh` is refused at `execve` with
/// `EPERM`; the same grants without these rules run `/bin/sh`.
///
/// Reads `caps.fs_capabilities()` rather than the plan's own lists so the
/// exec set is derived from *exactly* what Seatbelt was granted —
/// canonicalized, existence-checked, skipped where missing — and cannot
/// drift from it. `policy --render` states the rule (`process.exec:`)
/// instead of repeating the paths, for the same reason the filesystem
/// view note there does not repeat them.
///
/// Not a stacked second profile: `sandbox_init()` refuses a second call
/// from an already sandboxed process (`EPERM`, measured), so this has to
/// be in the one profile the keeper applies.
#[cfg(target_os = "macos")]
fn scope_exec_to_read_grants(
    mut caps: CapabilitySet,
    noexec: &[String],
    project_root: &Path,
) -> Result<CapabilitySet, CapabilitySetError> {
    let mut noexec_entries = Vec::with_capacity(noexec.len());
    for value in noexec {
        if let Some(entry) = resolve_and_validate(value, project_root)? {
            noexec_entries.push(entry);
        }
    }
    let mut rules = vec!["(deny process-exec*)".to_string()];
    let mut noexec_denies = Vec::new();
    for cap in caps.fs_capabilities() {
        if !matches!(cap.access, AccessMode::Read | AccessMode::ReadWrite) {
            continue;
        }
        let kind = if cap.is_file { "literal" } else { "subpath" };
        let mut spellings = vec![cap.resolved.as_path()];
        if cap.original != cap.resolved {
            spellings.push(cap.original.as_path());
        }
        if cap.access == AccessMode::Read
            && noexec_entries.iter().any(|e| {
                cap.resolved == e.canonical
                    || cap.original == e.as_written
                    || cap.resolved == e.as_written
            })
        {
            // nono 0.82 itself emits `(allow process-exec* (...))` for every
            // `Read` capability before appending `platform_rules`; emit an
            // explicit equal-specificity deny last so Seatbelt last-rule-wins
            // denies exec inside data-only grants (`add-pixi-macos-sdkroot`).
            for path in spellings {
                noexec_denies.push(format!(
                    "(deny process-exec* ({kind} \"{}\"))",
                    seatbelt_escape(path)
                ));
            }
            continue;
        }
        for path in spellings {
            rules.push(format!(
                "(allow process-exec* ({kind} \"{}\"))",
                seatbelt_escape(path)
            ));
        }
    }
    rules.extend(noexec_denies);
    for rule in rules {
        caps = caps.platform_rule(rule)?;
    }
    Ok(caps)
}

/// macOS only: let a session own the pty it is given.
///
/// The baseline grants `/dev/ptmx`, and `openpty()` gets its master from
/// there; the *slave* it then opens is `/dev/ttysNNN`, allocated per
/// session, which no literal grant can name in advance. The library
/// already emits a regex `file-ioctl` rule for exactly this pattern but
/// no read/write one, so every `devcroft shell` and every SSH pty session
/// failed with `keeper refused to spawn: Operation not permitted`
/// (docs/known-gaps.md, "Interactive pty sessions are refused on macOS").
/// Same mechanism as [`scope_exec_to_read_grants`]: a raw rule the
/// library appends last. The pattern is the library's own, so a slave
/// name the library would not let `ioctl` is not one this lets `open`.
#[cfg(target_os = "macos")]
fn grant_pty_slaves(caps: CapabilitySet) -> Result<CapabilitySet, CapabilitySetError> {
    Ok(caps.platform_rule("(allow file-read* file-write* (regex #\"^/dev/ttys[0-9]+$\"))")?)
}

/// macOS only: `filesystem_metadata`, one `file-read-metadata` rule per
/// entry, on the path itself (`literal`), never its subtree
/// (`fix-macos-agent-baseline` D3). For a symlink such as `/etc` that is
/// what lets a path through it resolve: a missing name beneath then fails
/// with `ENOENT` instead of `EPERM`, and what exists there stays as denied
/// as before, contents, listing and attributes alike. Emitted before
/// [`deny_writes`] and [`protect_local_temp`], so under Seatbelt's
/// last-rule-wins evaluation a later denial still wins where they meet.
/// Verbatim, not canonicalized: canonicalizing `/etc` would name
/// `/private/etc`, the directory, and leave the link unresolvable.
#[cfg(target_os = "macos")]
fn allow_metadata(
    mut caps: CapabilitySet,
    paths: &[String],
) -> Result<CapabilitySet, CapabilitySetError> {
    for path in paths {
        caps = caps.platform_rule(metadata_rule(path))?;
    }
    Ok(caps)
}

#[cfg(target_os = "macos")]
fn metadata_rule(path: &str) -> String {
    format!(
        "(allow file-read-metadata (literal \"{}\"))",
        seatbelt_escape(Path::new(path))
    )
}

/// macOS only: `filesystem_write_deny`, after every grant, so it wins under
/// Seatbelt's last-rule-wins evaluation. The exceptions are carved out of
/// the denial rather than allowed after it, so none can widen a grant.
#[cfg(target_os = "macos")]
fn deny_writes(
    mut caps: CapabilitySet,
    paths: &[String],
    except: &[String],
) -> Result<CapabilitySet, CapabilitySetError> {
    let spellings = |value: &str| {
        let path = PathBuf::from(value);
        let canonical = path.canonicalize().unwrap_or_else(|_| path.clone());
        let mut out = vec![path];
        if canonical != out[0] {
            out.push(canonical);
        }
        out
    };
    let kept: String = except
        .iter()
        .flat_map(|e| spellings(e))
        .map(|e| format!(" (require-not (subpath \"{}\"))", seatbelt_escape(&e)))
        .collect();
    for path in paths.iter().flat_map(|p| spellings(p)) {
        caps = caps.platform_rule(format!(
            "(deny file-write* (require-all (subpath \"{}\"){kept}))",
            seatbelt_escape(&path)
        ))?;
        // Nor its parent (`.devcroft`) moved aside with it.
        if let Some(parent) = path.parent() {
            caps = caps.platform_rule(format!(
                "(deny file-write-unlink (literal \"{}\"))",
                seatbelt_escape(parent)
            ))?;
        }
    }
    Ok(caps)
}

/// A path as a Seatbelt string literal body: `\` and `"` are the only
/// characters the profile grammar escapes inside `"..."`. The library
/// escapes the paths it emits itself; a `platform_rule` is verbatim, so
/// this is devcroft's to do for the rules above.
#[cfg(target_os = "macos")]
fn seatbelt_escape(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
}

/// Build a case-insensitive POSIX ERE matching `path` (and its subtree when
/// `is_dir` is true) for Apple SBPL `(regex #"...")` rules. Covers APFS/HFS+
/// case aliases (`DEVCROFT.TOML` vs `devcroft.toml`).
#[cfg(target_os = "macos")]
fn case_insensitive_sbpl_regex(path: &Path, is_dir: bool) -> String {
    let mut out = String::from("^");
    for ch in path.to_string_lossy().chars() {
        if ch.is_ascii_alphabetic() {
            out.push('[');
            out.push(ch.to_ascii_lowercase());
            out.push(ch.to_ascii_uppercase());
            out.push(']');
        } else if matches!(
            ch,
            '.' | '^'
                | '$'
                | '*'
                | '+'
                | '?'
                | '('
                | ')'
                | '['
                | ']'
                | '{'
                | '}'
                | '|'
                | '\\'
                | '"'
        ) {
            out.push('\\');
            out.push(ch);
        } else {
            out.push(ch);
        }
    }
    if is_dir {
        out.push_str("(/.*)?$");
    } else {
        out.push('$');
    }
    out
}

/// Both canonical and lexical spellings for a path on macOS (e.g. `/private/tmp/...`
/// and `/tmp/...`, `/private/var/...` and `/var/...`).
#[cfg(target_os = "macos")]
fn macos_path_spellings(value: &str) -> Vec<PathBuf> {
    let path = PathBuf::from(value);
    let mut out = vec![path.clone()];
    if let Ok(canon) = path.canonicalize()
        && !out.contains(&canon)
    {
        out.push(canon);
    }
    for prefix in ["/private/var", "/private/tmp"] {
        if let Some(rest) = path.to_string_lossy().strip_prefix(prefix) {
            let short = PathBuf::from(format!(
                "/{}{}",
                prefix.strip_prefix("/private/").unwrap(),
                rest
            ));
            if !out.contains(&short) {
                out.push(short);
            }
        }
    }
    for (short, priv_p) in [("/var", "/private/var"), ("/tmp", "/private/tmp")] {
        if let Some(rest) = path.to_string_lossy().strip_prefix(short)
            && (rest.is_empty() || rest.starts_with('/'))
        {
            let long = PathBuf::from(format!("{priv_p}{rest}"));
            if !out.contains(&long) {
                out.push(long);
            }
        }
    }
    out
}

/// macOS only: deny reading, writing, executing, linking, or cloning masked
/// files (`devcroft.toml`, `.devcroft/checkout-id`) across case and prefix
/// aliases (`add-manifest-approval` D9).
#[cfg(target_os = "macos")]
fn deny_masked_files(
    mut caps: CapabilitySet,
    paths: &[String],
) -> Result<CapabilitySet, CapabilitySetError> {
    for value in paths {
        let is_dir = Path::new(value).is_dir();
        for spelling in macos_path_spellings(value) {
            let rx = case_insensitive_sbpl_regex(&spelling, is_dir);
            caps = caps.platform_rule(format!(
                "(deny file-read* file-write* file-link file-clone process-exec* (regex #\"{rx}\"))"
            ))?;
            // Prevent moving `.devcroft` aside to evade `checkout-id` masking.
            if let Some(parent) = spelling.parent()
                && parent
                    .file_name()
                    .is_some_and(|n| n.eq_ignore_ascii_case(".devcroft"))
            {
                let prx = case_insensitive_sbpl_regex(parent, false);
                caps = caps.platform_rule(format!(
                    "(deny file-write-unlink file-write-create (regex #\"{prx}\"))"
                ))?;
            }
        }
    }
    Ok(caps)
}

/// macOS only: deny writing, linking, or cloning untrusted Git state and
/// workspace hook paths (`add-manifest-approval` D11), plus prevent renaming
/// `.git` itself out of the way (measured live: without this, `mv .git` succeeds).
#[cfg(target_os = "macos")]
fn deny_readonly_protected(
    mut caps: CapabilitySet,
    paths: &[String],
) -> Result<CapabilitySet, CapabilitySetError> {
    let mut git_dirs_locked = Vec::new();
    for value in paths {
        let is_dir = Path::new(value).is_dir();
        for spelling in macos_path_spellings(value) {
            let rx = case_insensitive_sbpl_regex(&spelling, is_dir);
            caps = caps.platform_rule(format!(
                "(deny file-write* file-link file-clone (regex #\"{rx}\"))"
            ))?;
            // Lock `.git` directory entry itself against rename/unlink so
            // an attacker cannot swap in a fresh `.git/hooks/` or `.git/config`.
            if let Some(parent) = spelling.parent()
                && parent
                    .file_name()
                    .is_some_and(|n| n.eq_ignore_ascii_case(".git"))
                && !git_dirs_locked.contains(&parent.to_path_buf())
            {
                let prx = case_insensitive_sbpl_regex(parent, false);
                caps = caps.platform_rule(format!(
                    "(deny file-write-unlink file-write-create (regex #\"{prx}\"))"
                ))?;
                git_dirs_locked.push(parent.to_path_buf());
            }
        }
    }
    Ok(caps)
}

#[cfg(target_os = "macos")]
fn protect_local_temp(
    mut caps: CapabilitySet,
    own: Option<&str>,
) -> Result<CapabilitySet, CapabilitySetError> {
    let parent = crate::runtime::local_temp::parent();
    let lexical_parent = Path::new("/tmp").join(parent.file_name().unwrap());
    let exceptions = own
        .and_then(|own| Path::new(own).strip_prefix(&parent).ok())
        .filter(|name| name.components().count() == 1)
        .map_or_else(String::new, |name| {
            [&parent, &lexical_parent]
                .into_iter()
                .map(|p| {
                    format!(
                        " (require-not (subpath \"{}\"))",
                        seatbelt_escape(&p.join(name))
                    )
                })
                .collect()
        });
    for path in [&parent, &lexical_parent] {
        let path = seatbelt_escape(path);
        caps = caps.platform_rule(format!(
            "(deny file-read* file-write* process-exec* (require-all (subpath \"{path}\"){exceptions}))"
        ))?;
        // realpath needs metadata on ancestors of the granted directory.
        caps = caps.platform_rule(format!("(allow file-read-metadata (literal \"{path}\"))"))?;
    }
    Ok(caps)
}

/// Every `filesystem_deny` entry against every `filesystem_allow`/
/// `filesystem_read` entry — same `is_within` containment model `why.rs`
/// already uses for attribution, applied here to reject a conflict devcroft
/// cannot enforce rather than compile a sandbox that silently doesn't.
///
/// Includes an *exact* match between a deny and an allow entry, not just a
/// strictly nested one — `is_within(x, x)` is true by construction, and an
/// earlier version of this function excluded that case with `deny !=
/// allow`, on the reasoning (never written down, reconstructed by git
/// history and by checking which entries can ever produce an exact match
/// at all) that identical strings "aren't really overlapping". They are:
/// `DEVCROFT_DATA_DIR` is the only `filesystem_deny` entry `policy::compile`
/// ever pushes unconditionally (`SENSITIVE_PATHS` entries are *omitted* from
/// deny when granted, so they never reach this function carrying the same
/// string an allow entry does), so the only way `deny == allow` could ever
/// happen was a manifest granting `~/.local/share/devcroft` verbatim — and
/// the exclusion let that compile silently. Confirmed live: `policy
/// --render` showed the grant under `filesystem.allow`, the baseline deny
/// unchanged underneath it, `why` reported the path DENIED, and Landlock got
/// a real read-write grant to the directory holding this sandbox's
/// ephemeral SSH host key — the exact "baseline denials always win,
/// including devcroft's own data dir" invariant this project states as
/// load-bearing, silently violated by two checks each independently
/// assuming the other would catch it. `DEVCROFT_DATA_DIR`'s own doc comment
/// already says "never overridable by the manifest"; this is what makes
/// that literally true rather than aspirational.
fn check_no_deny_overlaps_allow(
    plan: &CapabilityPlan,
    project_root: &Path,
) -> Result<(), CapabilitySetError> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    for deny in &plan.filesystem_deny {
        let deny_raw = resolve_with_home(deny, project_root, home.as_deref());
        let Ok(deny_canon) = resolve_canonical_or_ancestor(&deny_raw) else {
            continue;
        };
        for allow in plan
            .filesystem_allow
            .iter()
            .chain(&plan.filesystem_read)
            .chain(&plan.filesystem_read_noexec)
        {
            if is_within(deny, allow) {
                return Err(CapabilitySetError::DenyOverlapsAllow {
                    deny: deny.clone(),
                    allow: allow.clone(),
                });
            }
            let allow_raw = resolve_with_home(allow, project_root, home.as_deref());
            if let Ok(allow_canon) = resolve_canonical_or_ancestor(&allow_raw)
                && paths_overlap(&allow_canon, &deny_canon)
            {
                return Err(CapabilitySetError::DenyOverlapsAllow {
                    deny: deny.clone(),
                    allow: allow.clone(),
                });
            }
        }
    }
    Ok(())
}

fn grant(
    caps: CapabilitySet,
    value: &str,
    project_root: &Path,
    mode: AccessMode,
) -> Result<CapabilitySet, CapabilitySetError> {
    let Some(grant) = resolve_and_validate(value, project_root)? else {
        return Ok(caps);
    };
    // The **non-canonical** path, deliberately (`fix-symlinked-grant-
    // spelling`). `nono` canonicalizes internally — atomically, with no
    // separate `exists()` check and therefore no TOCTOU window, by its
    // own documented design — and keeps what it was handed as the
    // capability's `original`. Its macOS backend then emits a Seatbelt
    // rule for `original` *and* `resolved` when they differ, with a
    // comment naming `/tmp` vs `/private/tmp` as the case.
    //
    // Handing it the already-canonical path made `original == resolved`,
    // so that branch never fired and a sandbox denied `/tmp/x` while
    // granting `/private/tmp/x` — the same directory. devcroft was
    // defeating a mechanism the library already had, one step before the
    // call.
    Ok(if grant.canonical.is_dir() {
        caps.allow_path(grant.as_written, mode)?
    } else {
        caps.allow_file(grant.as_written, mode)?
    })
}

/// Resolve one `filesystem.allow`/`filesystem.read` entry to a real,
/// canonical, existing path — or `None` if this host has nothing there
/// (tolerated, not an error; see the module doc's multiarch
/// `KEEPER_SYSTEM_READ` example). Shared by [`grant`] (which hands the
/// result to `nono`) and [`CapabilityPlan::resolved_grants`] (which hands
/// it to the mount view), so the two can never resolve the same manifest
/// entry to two different real paths.
///
/// Always canonicalizes the result, not only for the project-relative
/// symlink-escape check below — `nono::allow_path`/`allow_file` already
/// canonicalize internally (confirmed by `capability_set.rs`'s own test
/// comment: "`resolved` is what `allow_path` canonicalized"), and the
/// mount view needs the same real target, not a symlink that could point
/// somewhere the view doesn't otherwise contain.
fn resolve_and_validate(
    value: &str,
    project_root: &Path,
) -> Result<Option<ResolvedEntry>, CapabilitySetError> {
    let resolved = resolve(value, project_root);
    if !resolved.exists() {
        return Ok(None);
    }
    let canonical_target =
        resolved
            .canonicalize()
            .map_err(|source| CapabilitySetError::Canonicalize {
                value: value.to_string(),
                source,
            })?;
    Ok(Some(ResolvedEntry {
        as_written: resolved,
        canonical: canonical_target,
    }))
}

struct ResolvedEntry {
    as_written: PathBuf,
    canonical: PathBuf,
}

fn resolve(value: &str, project_root: &Path) -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    resolve_with_home(value, project_root, home.as_deref())
}

fn resolve_with_home(value: &str, project_root: &Path, home: Option<&Path>) -> PathBuf {
    if let Some(p) = expand_home_or_path(value, home) {
        return p;
    }
    if value == "." {
        project_root.to_path_buf()
    } else if value.starts_with('~') {
        PathBuf::from(value)
    } else {
        project_root.join(value)
    }
}

#[cfg(test)]
mod tests {
    /// `add-confined-materialization` C2: the keychain denial becomes one
    /// Seatbelt rule per service, accepted by the library's rule validation
    /// and placed after the rules it generates.
    #[cfg(target_os = "macos")]
    #[test]
    fn mach_lookup_denials_become_platform_rules() {
        let (manifest, _) = crate::config::parse("[sandbox]\nname = \"m\"\n").unwrap();
        let mut plan = crate::policy::compile(&manifest).to_capability_plan();
        plan.mach_lookup_deny = vec!["com.apple.secd".into(), "com.apple.SecurityServer".into()];
        let caps = plan
            .to_capability_set(std::path::Path::new("/tmp"))
            .unwrap();
        let rules = caps.platform_rules();
        let position = |r: &str| rules.iter().position(|x| x == r);
        let secd = position("(deny mach-lookup (global-name \"com.apple.secd\"))");
        let server = position("(deny mach-lookup (global-name \"com.apple.SecurityServer\"))");
        assert!(secd.is_some() && server.is_some(), "{rules:#?}");
        assert!(
            rules
                .iter()
                .position(|r| r == "(deny process-exec*)")
                .is_some_and(|exec| exec < secd.unwrap()),
            "{rules:#?}"
        );
    }

    /// `fix-macos-agent-baseline` D3: one metadata rule per entry, on the
    /// path itself and escaped, after the grants and before devcroft's own
    /// denials, so a denial that meets it still wins; and none of it reaches
    /// exec scoping or the resolved grants the Linux mount view is built from.
    #[cfg(target_os = "macos")]
    #[test]
    fn metadata_rules_precede_the_denials_and_grant_nothing_else() {
        let (manifest, _) = crate::config::parse("[sandbox]\nname = \"m\"\n").unwrap();
        let mut plan = crate::policy::compile(&manifest).to_capability_plan();
        assert_eq!(plan.filesystem_metadata, ["/etc"]);
        plan.filesystem_metadata.push("/odd\"dir".into());
        plan.filesystem_write_deny = vec!["/p/.devcroft/m".into()];
        let caps = plan
            .to_capability_set(std::path::Path::new("/tmp"))
            .unwrap();
        let rules = caps.platform_rules();
        let position = |r: &str| rules.iter().position(|x| x == r);
        let etc = position("(allow file-read-metadata (literal \"/etc\"))");
        let odd = position("(allow file-read-metadata (literal \"/odd\\\"dir\"))");
        assert!(etc.is_some() && odd.is_some(), "{rules:#?}");
        assert!(
            !rules
                .iter()
                .any(|r| r.contains("subpath \"/etc") || r.contains("/private/etc")),
            "the link only, never the tree: {rules:#?}"
        );
        let first_deny = rules
            .iter()
            .position(|r| r.starts_with("(deny file-"))
            .expect("write and temp denials");
        assert!(odd.unwrap() < first_deny, "{rules:#?}");
        let exec = position("(deny process-exec*)").unwrap();
        assert!(exec < etc.unwrap(), "{rules:#?}");
        assert!(
            !rules
                .iter()
                .any(|r| r.contains("process-exec") && r.contains("/etc")),
            "{rules:#?}"
        );
        let grants = plan.resolved_grants(std::path::Path::new("/tmp")).unwrap();
        assert!(
            !grants.iter().any(|g| g.path.ends_with("etc")),
            "{grants:#?}"
        );
    }

    /// `add-mise-provider` M4: a write grant above or inside the shared
    /// artifact store is refused; a read grant and a disjoint write are not.
    #[test]
    fn a_write_grant_overlapping_the_artifact_store_is_found_in_both_directions() {
        use super::{AccessMode, ResolvedGrant, write_overlap};
        use std::path::PathBuf;
        let store = PathBuf::from("/home/u/.local/share/devcroft-artifacts/mise");
        let grant = |p: &str, mode| ResolvedGrant {
            path: PathBuf::from(p),
            mode,
        };
        for path in [
            "/home/u",
            "/home/u/.local/share/devcroft-artifacts",
            "/home/u/.local/share/devcroft-artifacts/mise/abc/data",
        ] {
            let found = write_overlap(&[grant(path, AccessMode::ReadWrite)], store.clone());
            assert_eq!(found, Some((PathBuf::from(path), store.clone())), "{path}");
        }
        assert_eq!(
            write_overlap(
                &[
                    grant("/home/u", AccessMode::Read),
                    grant("/home/u/project", AccessMode::ReadWrite),
                    grant(
                        "/home/u/.local/share/devcroft-artifacts-other",
                        AccessMode::ReadWrite
                    ),
                ],
                store,
            ),
            None
        );
    }

    /// `allow-loopback-ephemeral-ports` spec: "An existing manifest is
    /// unaffected". The serialized plan, which is what `profile.json`
    /// carries, has no trace of the key unless it is set.
    #[test]
    fn loopback_key_leaves_an_unset_profile_byte_identical() {
        let plan = |extra: &str| {
            let (m, _) = crate::config::parse(&format!(
                "[sandbox]\nname = \"lb\"\n[network]\ndefault = \"deny\"\nports = [8080]\n{extra}"
            ))
            .unwrap();
            let compiled = super::super::compile(&m);
            (
                serde_json::to_string(&compiled).unwrap(),
                serde_json::to_string(&compiled.to_capability_plan()).unwrap(),
            )
        };
        let (policy, plan_json) = plan("");
        assert!(!policy.contains("loopback") && !plan_json.contains("loopback"));
        // `"declared"` spelled out is the default, and must serialize as
        // the absence of the key does.
        assert_eq!(plan("loopback = \"declared\"\n"), (policy, plan_json));
        let (policy, plan_json) = plan("loopback = \"any\"\n");
        assert!(policy.contains("\"network_loopback_any\":true"), "{policy}");
        assert!(
            plan_json.contains("\"network_loopback_any\":true"),
            "{plan_json}"
        );
    }

    use super::*;
    use crate::config::parse;
    use crate::policy::compile;

    /// A directory no other test in this binary can be handed.
    ///
    /// This used to key on the wall clock's nanoseconds, which is not the same
    /// as being unique: macOS's `SystemTime` granularity is coarser than a
    /// nanosecond, so two tests starting in the same tick got the *same*
    /// directory, and whichever finished first deleted the other's fixture
    /// mid-run. That produced an intermittent
    /// `Canonicalize { source: NotFound }` in whichever test was unlucky —
    /// reproduced here as one failure in roughly two runs at the default
    /// thread count, and invisible at `--test-threads=4`.
    ///
    /// A counter is collision-free by construction rather than by hoping the
    /// clock is fine-grained enough.
    fn project_dir() -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        std::env::temp_dir().join(format!(
            "devcroft-capset-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ))
    }

    /// design.md L1, as compiled: `"any"` is `AllowAll` with no per-port
    /// rule, which nono 0.77 turns into an empty `handled_access_net`. The
    /// proxy port and the declared ports must not leak back in as rules,
    /// or Landlock would handle TCP again and refuse every other port.
    #[test]
    fn loopback_any_compiles_to_no_tcp_port_rule_at_all() {
        let root = project_dir();
        std::fs::create_dir_all(&root).unwrap();
        let (manifest, _) = parse(
            "[sandbox]\nname = \"capsettest\"\n[network]\ndefault = \"deny\"\n\
             allow = [\"example.com\"]\nports = [8080]\nloopback = \"any\"\n",
        )
        .unwrap();
        let caps = compile(&manifest)
            .with_proxy_port(45000)
            .to_capability_plan()
            .to_capability_set(&root)
            .unwrap();
        assert_eq!(*caps.network_mode(), NetworkMode::AllowAll);
        assert!(
            caps.localhost_ports().is_empty(),
            "{:?}",
            caps.localhost_ports()
        );

        // The control: the same manifest without the key is still gated.
        let (manifest, _) = parse(
            "[sandbox]\nname = \"capsettest\"\n[network]\ndefault = \"deny\"\n\
             allow = [\"example.com\"]\nports = [8080]\n",
        )
        .unwrap();
        let caps = compile(&manifest)
            .with_proxy_port(45000)
            .to_capability_plan()
            .to_capability_set(&root)
            .unwrap();
        assert!(matches!(
            caps.network_mode(),
            NetworkMode::ProxyOnly { port: 45000, .. }
        ));
        assert_eq!(caps.localhost_ports(), &[8080]);
    }

    #[test]
    fn grants_the_project_root_read_write() {
        let root = project_dir();
        std::fs::create_dir_all(&root).unwrap();
        let (manifest, _) = parse("[sandbox]\nname = \"capsettest\"\n").unwrap();

        let caps = compile(&manifest)
            .to_capability_plan()
            .to_capability_set(&root)
            .unwrap();

        // `resolved` is what `allow_path` canonicalized, so compare
        // against the canonical root: on macOS `temp_dir()` hands back a
        // `/var/...` path and `/var` is a symlink to `/private/var`.
        let canonical_root = root.canonicalize().unwrap();
        assert!(
            caps.fs_capabilities()
                .iter()
                .any(|c| c.resolved == canonical_root && c.access == AccessMode::ReadWrite)
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn nonexistent_grant_is_skipped_not_an_error() {
        let root = project_dir();
        std::fs::create_dir_all(&root).unwrap();
        let (manifest, _) = parse("[sandbox]\nname = \"capsettest\"\n").unwrap();

        // Must not error: a nonexistent read grant is tolerated, matching
        // KEEPER_SYSTEM_READ's multiarch entries.
        let mut plan = compile(&manifest).to_capability_plan();
        plan.filesystem_read
            .push("/this/path/does/not/exist/anywhere".to_owned());
        let caps = plan.to_capability_set(&root).unwrap();
        assert!(
            !caps
                .fs_capabilities()
                .iter()
                .any(|c| c.original == std::path::Path::new("/this/path/does/not/exist/anywhere"))
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The traversal this check exists to close: a project-relative
    /// entry that is a symlink to somewhere outside the project must be
    /// rejected, not silently granted while `policy --render` shows it
    /// as an ordinary in-project string — confirmed live at the CLI
    /// level (a symlink to a scratch "credential" directory, granted
    /// despite reading as `credential-link` in the manifest) and here at
    /// the unit level so the guarantee doesn't depend on remembering to
    /// `fix-symlinked-grant-spelling`: the resolver keeps the manifest's
    /// own spelling alongside the canonical one, because `nono` emits a
    /// backend rule for each when they differ and can only do that if it
    /// is handed the pre-canonical path.
    ///
    /// Asserted on both platforms rather than skipped on one: where a
    /// symlink is involved the two must differ, and where none is they
    /// must match — an implementation that canonicalized both, or
    /// neither, fails one half.
    #[test]
    fn the_resolver_keeps_both_spellings_of_a_path() {
        let scratch = project_dir();
        std::fs::create_dir_all(scratch.join("real")).unwrap();
        // The *canonical* root, so the only divergence under test is the
        // entry's own symlink. Found by this test failing: on macOS the
        // scratch root is itself under `/var/folders` → `/private/var`,
        // so every grant diverges there — which is the bug's real reach,
        // and would have made the control below assert nothing.
        let root = scratch.canonicalize().unwrap();
        std::os::unix::fs::symlink(root.join("real"), root.join("link")).unwrap();

        let through_link = resolve_and_validate("link", &root)
            .unwrap()
            .expect("the link exists");
        assert!(
            through_link.as_written.ends_with("link"),
            "the manifest's spelling must survive, got {}",
            through_link.as_written.display()
        );
        assert!(
            through_link.canonical.ends_with("real"),
            "the canonical form must follow the symlink, got {}",
            through_link.canonical.display()
        );

        // And the other half: no symlink, no divergence. Without this a
        // resolver that never canonicalized would pass the assertions
        // above.
        let direct = resolve_and_validate("real", &root)
            .unwrap()
            .expect("the directory exists");
        assert_eq!(
            direct.as_written, direct.canonical,
            "with no symlink on the path the two spellings are one"
        );

        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[test]
    fn root_check_refuses_home_missing_denials_inside_ssh_and_symlinks() {
        let home = project_dir();
        std::fs::create_dir_all(&home).unwrap();
        // Fresh home with none of .ssh/.aws/.config/gcloud/.kube/.local/share/devcroft:
        let err = check_project_root_with_home(&home, Some(&home)).unwrap_err();
        assert!(
            err.denied.contains(".local/share/devcroft") || err.denied.contains(".ssh"),
            "{err}"
        );

        // Inside ~/.ssh even before ~/.ssh exists:
        let inside = home.join(".ssh/proj");
        std::fs::create_dir_all(&inside).unwrap();
        let err = check_project_root_with_home(&inside, Some(&home)).unwrap_err();
        assert_eq!(err.denied, "~/.ssh");

        // Symlinked root whose target contains ~/.aws:
        let link = project_dir();
        std::os::unix::fs::symlink(&home, &link).unwrap();
        let err = check_project_root_with_home(&link, Some(&home)).unwrap_err();
        assert!(err.root == home.canonicalize().unwrap(), "{err}");

        // Sibling project under home does not overlap:
        let ok_proj = home.join("work/app");
        std::fs::create_dir_all(&ok_proj).unwrap();
        check_project_root_with_home(&ok_proj, Some(&home)).unwrap();

        let _ = std::fs::remove_file(&link);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn effective_grants_refuse_symlink_to_credential_or_data_dir_ancestor_and_permit_sibling() {
        let home = project_dir();
        let proj = home.join("work/proj");
        std::fs::create_dir_all(home.join(".aws")).unwrap();
        std::fs::create_dir_all(&proj).unwrap();
        let symlink_dir = project_dir();
        std::fs::create_dir_all(&symlink_dir).unwrap();
        let aws_link = symlink_dir.join("via-provider");
        std::os::unix::fs::symlink(home.join(".aws"), &aws_link).unwrap();

        let manifest = parse("[sandbox]\nname = \"eff\"\n").unwrap().0;

        // 1. Provider grant through symlink to ~/.aws -> OverlapLayer::Provider
        let with_symlink = compile(&manifest)
            .with_provider_grants("test", &[aws_link.to_string_lossy().into_owned()]);
        let err = with_symlink
            .check_effective_grants_with_home(&proj, Some(&home))
            .unwrap_err();
        assert_eq!(err.layer(), OverlapLayer::Provider);
        assert_eq!(err.denied, "~/.aws");
        assert_eq!(err.origin, Origin::Provider("test"));

        // 2. Grant containing devcroft's data dir -> refused
        let containing =
            compile(&manifest).with_provider_grants("test", &[home.to_string_lossy().into_owned()]);
        let err = containing
            .check_effective_grants_with_home(&proj, Some(&home))
            .unwrap_err();
        assert_eq!(err.layer(), OverlapLayer::Provider);

        // 3. Permitted control: provider grant under HOME beside denied paths
        let sibling = home.join("cache/pkg");
        std::fs::create_dir_all(&sibling).unwrap();
        compile(&manifest)
            .with_provider_grants("test", &[sibling.to_string_lossy().into_owned()])
            .check_effective_grants_with_home(&proj, Some(&home))
            .unwrap();

        let _ = std::fs::remove_dir_all(&symlink_dir);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn deny_nested_inside_a_broader_allow_is_a_compile_error() {
        let root = project_dir();
        std::fs::create_dir_all(root.join("nested")).unwrap();
        let (manifest, _) = parse("[sandbox]\nname = \"capsettest\"\n").unwrap();

        let mut plan = compile(&manifest).to_capability_plan();
        plan.filesystem_deny.push("nested".to_owned());
        let err = plan.to_capability_set(&root).unwrap_err();
        assert!(matches!(err, CapabilitySetError::DenyOverlapsAllow { .. }));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn exact_match_between_deny_and_allow_is_also_a_compile_error() {
        let root = project_dir();
        std::fs::create_dir_all(&root).unwrap();
        let (manifest, _) = parse("[sandbox]\nname = \"capsettest\"\n").unwrap();

        let mut plan = compile(&manifest).to_capability_plan();
        plan.filesystem_allow
            .push("~/.local/share/devcroft".to_owned());
        let err = plan.to_capability_set(&root).unwrap_err();
        assert!(
            matches!(err, CapabilitySetError::DenyOverlapsAllow { .. }),
            "expected a DenyOverlapsAllow error, got: {err}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resolved_grants_reports_the_project_root_read_write_and_a_read_grant() {
        let root = project_dir();
        std::fs::create_dir_all(root.join("data")).unwrap();
        let (manifest, _) = parse("[sandbox]\nname = \"capsettest\"\n").unwrap();

        let mut plan = compile(&manifest).to_capability_plan();
        plan.filesystem_read.push("data".to_owned());
        let grants = plan.resolved_grants(&root).unwrap();

        let canonical_root = root.canonicalize().unwrap();
        assert!(
            grants
                .iter()
                .any(|g| g.path == canonical_root && g.mode == AccessMode::ReadWrite)
        );
        assert!(
            grants
                .iter()
                .any(|g| g.path == root.join("data").canonicalize().unwrap()
                    && g.mode == AccessMode::Read)
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The same tolerance `to_capability_set` has: a grant this host
    /// simply doesn't have is skipped, not an error — `resolved_grants`
    /// must agree, or the mount view would fail closed on hosts where
    /// Landlock itself degrades gracefully (the multiarch
    /// `KEEPER_SYSTEM_READ` case).
    #[test]
    fn resolved_grants_skips_a_path_this_host_does_not_have() {
        let root = project_dir();
        std::fs::create_dir_all(&root).unwrap();
        let (manifest, _) = parse(
            r#"
            [sandbox]
            name = "capsettest"
            "#,
        )
        .unwrap();

        let grants = compile(&manifest)
            .with_provider_grants("nix", &["/this/path/does/not/exist/anywhere".to_string()])
            .to_capability_plan()
            .resolved_grants(&root)
            .unwrap();

        assert!(
            !grants
                .iter()
                .any(|g| g.path == std::path::Path::new("/this/path/does/not/exist/anywhere"))
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn plan_round_trips_through_json() {
        let (manifest, _) = parse("[sandbox]\nname = \"capsettest\"\n").unwrap();
        let plan = compile(&manifest).to_capability_plan();
        let json = serde_json::to_string(&plan).unwrap();
        let back: CapabilityPlan = serde_json::from_str(&json).unwrap();
        assert_eq!(plan, back);
    }

    /// The exec set is the read set, both spellings, and nothing else —
    /// asserted on the rules themselves, because the live measurement
    /// (`tests/devbox_provider_e2e.rs`, host gcc refused) needs a closure
    /// and this does not.
    #[cfg(target_os = "macos")]
    #[test]
    fn exec_is_scoped_to_the_read_grants_in_both_spellings() {
        let root = project_dir();
        std::fs::create_dir_all(&root).unwrap();
        let (manifest, _) = parse("[sandbox]\nname = \"capsettest\"\n").unwrap();

        let caps = compile(&manifest)
            .to_capability_plan()
            .to_capability_set(&root)
            .unwrap();
        let rules = caps.platform_rules();

        // The blanket deny comes first, so every allow after it is what
        // wins under last-rule-wins — the order is the correctness.
        assert_eq!(rules[0], "(deny process-exec*)");
        let canonical_root = root.canonicalize().unwrap();
        let allow_for = |p: &Path| format!("(allow process-exec* (subpath \"{}\"))", p.display());
        assert!(rules.contains(&allow_for(&canonical_root)), "{rules:?}");
        // `temp_dir()` is under `/var`, a symlink to `/private/var`: the
        // library grants `file-read*` on both spellings, so exec must too.
        // The original spelling is the one the library was handed —
        // `<root>/.`, the manifest's `"."` joined — so match on prefix.
        assert_ne!(root, canonical_root, "this test needs a symlinked root");
        let original_prefix = format!("(allow process-exec* (subpath \"{}", root.display());
        assert!(
            rules.iter().any(|r| r.starts_with(&original_prefix)),
            "{rules:?}"
        );
        // Nothing the read set does not contain.
        assert!(!rules.iter().any(|r| r.contains("/usr/bin")), "{rules:?}");
        assert!(
            !rules.iter().any(|r| r == "(allow process-exec*)"),
            "{rules:?}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn noexec_read_grants_allow_read_without_process_exec() {
        let root = project_dir();
        let outside = std::env::temp_dir().join(format!(
            "devcroft-noexec-sdk-{}-{}",
            std::process::id(),
            root.file_name().unwrap().to_string_lossy()
        ));
        let sdk = outside.join("SDKs/MacOSX.sdk");
        std::fs::create_dir_all(&sdk).unwrap();
        let (manifest, _) = parse("[sandbox]\nname = \"capsetnoexec\"\n").unwrap();

        let compiled = compile(&manifest).with_macos_sdk_grant(sdk.to_string_lossy().into_owned());
        let plan = compiled.to_capability_plan();
        assert!(
            plan.filesystem_read_noexec
                .iter()
                .any(|p| p.ends_with("MacOSX.sdk"))
        );
        let caps = plan.to_capability_set(&root).unwrap();
        let rules = caps.platform_rules();
        let canonical_sdk = sdk.canonicalize().unwrap();
        let canonical_str = canonical_sdk.to_string_lossy().into_owned();
        assert!(
            !rules
                .iter()
                .any(|r| r.starts_with("(allow process-exec*") && r.contains(&canonical_str)),
            "noexec grant must not emit allow process-exec rule: {rules:?}"
        );
        assert!(
            rules.iter().any(|r| {
                r == &format!(
                    "(deny process-exec* (subpath \"{}\"))",
                    seatbelt_escape(&canonical_sdk)
                )
            }),
            "noexec grant must emit explicit deny process-exec rule: {rules:?}"
        );
        assert!(
            caps.fs_capabilities()
                .iter()
                .any(|c| c.resolved == canonical_sdk && c.access == AccessMode::Read)
        );

        let _ = std::fs::remove_dir_all(&outside);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn seatbelt_noexec_denies_exec_while_allowing_read() {
        const CHILD_ENV: &str = "DEVCROFT_SEATBELT_NOEXEC_CHILD";
        if let Ok(spec) = std::env::var(CHILD_ENV) {
            let mut parts = spec.splitn(2, '\n');
            let project_root = PathBuf::from(parts.next().unwrap());
            let sdk = PathBuf::from(parts.next().unwrap());
            let (manifest, _) = parse("[sandbox]\nname = \"seatbeltnoexecchild\"\n").unwrap();
            let caps = compile(&manifest)
                .with_macos_sdk_grant(sdk.to_string_lossy().into_owned())
                .to_capability_plan()
                .to_capability_set(&project_root)
                .unwrap();
            if let Err(e) = nono::Sandbox::apply_auto(&caps) {
                let msg = e.to_string();
                if msg.contains("Operation not permitted") {
                    eprintln!("skipping: Seatbelt cannot nest in this environment ({msg})");
                    return;
                }
                panic!("unexpected Seatbelt apply_auto failure: {msg}");
            }

            let settings = std::fs::read_to_string(sdk.join("SDKSettings.json")).unwrap();
            assert_eq!(settings, "{\"Version\":\"15.5\"}");

            let sh_err = std::process::Command::new(sdk.join("hello.sh"))
                .output()
                .expect_err("noexec script inside macOS SDK must not execute");
            assert_eq!(
                sh_err.kind(),
                std::io::ErrorKind::PermissionDenied,
                "expected EPERM for noexec script: {sh_err}"
            );

            let bin_err = std::process::Command::new(sdk.join("hello-bin"))
                .arg("--help")
                .output()
                .expect_err("noexec binary inside macOS SDK must not execute");
            assert_eq!(
                bin_err.kind(),
                std::io::ErrorKind::PermissionDenied,
                "expected EPERM for noexec binary: {bin_err}"
            );
            return;
        }

        if !crate::policy::backend_supported() {
            eprintln!("skipping: this host has no usable Seatbelt support");
            return;
        }

        use std::os::unix::fs::PermissionsExt;
        let root = project_dir();
        let outside = std::env::temp_dir().join(format!(
            "devcroft-seatbelt-noexec-{}-{}",
            std::process::id(),
            root.file_name().unwrap().to_string_lossy()
        ));
        let sdk = outside.join("SDKs/MacOSX15.5.sdk");
        std::fs::create_dir_all(&sdk).unwrap();
        let canonical_sdk = sdk.canonicalize().unwrap();
        std::fs::write(
            canonical_sdk.join("SDKSettings.json"),
            "{\"Version\":\"15.5\"}",
        )
        .unwrap();
        let script = canonical_sdk.join("hello.sh");
        std::fs::write(&script, "#!/bin/sh\necho ok\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let exe = std::env::current_exe().unwrap();
        let bin = canonical_sdk.join("hello-bin");
        std::fs::copy(&exe, &bin).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let out = std::process::Command::new(&exe)
            .args([
                "--exact",
                "policy::capability_set::tests::seatbelt_noexec_denies_exec_while_allowing_read",
                "--nocapture",
            ])
            .env(
                CHILD_ENV,
                format!("{}\n{}", root.display(), canonical_sdk.display()),
            )
            .output()
            .unwrap();
        let _ = std::fs::remove_dir_all(&outside);
        let _ = std::fs::remove_dir_all(&root);
        let child_stderr = String::from_utf8_lossy(&out.stderr);
        if child_stderr.contains("skipping:") {
            eprintln!("{}", child_stderr.trim_end());
        }
        assert!(
            out.status.success(),
            "child Seatbelt noexec probe failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            child_stderr
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn pty_slaves_are_readable_and_writable_by_pattern() {
        let root = project_dir();
        std::fs::create_dir_all(&root).unwrap();
        let (manifest, _) = parse("[sandbox]\nname = \"capsettest\"\n").unwrap();

        let caps = compile(&manifest)
            .to_capability_plan()
            .to_capability_set(&root)
            .unwrap();

        assert!(
            caps.platform_rules()
                .iter()
                .any(|r| r == "(allow file-read* file-write* (regex #\"^/dev/ttys[0-9]+$\"))"),
            "{:?}",
            caps.platform_rules()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn seatbelt_escape_handles_the_two_characters_the_grammar_escapes() {
        assert_eq!(seatbelt_escape(Path::new("/a/b")), "/a/b");
        assert_eq!(
            seatbelt_escape(Path::new("/a \"b\"/c\\d")),
            "/a \\\"b\\\"/c\\\\d"
        );
    }
}
