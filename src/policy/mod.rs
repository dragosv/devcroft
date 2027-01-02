//! Compiles a [`Manifest`] plus baseline denials
//! into a [`CompiledPolicy`], projected into the `nono` library's
//! `CapabilitySet` for the process tier's self-restriction
//! (`use-nono-library`) — deterministic, and with every rule traceable
//! back to the manifest key, provider, or baseline default that produced
//! it.

mod capability_set;
mod degraded;
mod render;
mod why;

pub use capability_set::{
    BaselineOverlapError, CapabilityPlan, CapabilitySetError, EffectiveGrantOverlap, OverlapLayer,
    PackageManagerAuthority, ResolvedGrant, artifact_store_write_overlap,
    check_project_root_against_baseline_denials, package_manager_authority,
    resolve_canonical_or_ancestor,
};
pub use degraded::{
    DegradedCapability, backend_support, backend_supported, detect as detect_degraded,
};
pub(crate) use render::render_base_runtime;
pub use render::{diff_labeled, render, render_materialization, render_provisioning};
pub use why::{Explanation, Op, why_host, why_host_in_contexts, why_path, why_resolved};

use crate::config::{Manifest, NetworkDefault};
use crate::paths::SENSITIVE_PATHS;

/// devcroft's own data dir (client keypair, host keys). Always denied,
/// regardless of manifest contents — see the policy spec's "Baseline
/// denials" requirement.
const DEVCROFT_DATA_DIR: &str = "~/.local/share/devcroft";

/// Explicit read grants replacing what nono-cli's `system_read_linux_core`
/// / `system_read_macos` groups used to supply implicitly under the
/// exec-based process tier (own-policy-baseline) — sized for the
/// host-linked keeper binary's own needs (dynamic linker, libc, entropy),
/// not for project code, which gets its toolchain from the provider's
/// closure and is granted nothing here. Unlike own-policy-baseline's
/// `groups.exclude`, there is no group mechanism left to exclude *from*
/// under `use-nono-library`'s raw `CapabilitySet` — this is simply the
/// full explicit grant, still needed for the same reason.
///
/// Linux: mirrors the multiarch triplets nono's own group grants
/// unconditionally regardless of host arch (`/lib/x86_64-linux-gnu` and
/// `/lib/aarch64-linux-gnu` both, verified via `nono profile groups
/// system_read_linux_core --json`) rather than detecting the host triplet,
/// since a wrong guess would silently fail to load the keeper on whichever
/// arch it guessed wrong for. `/dev/urandom`: exercised continuously, not
/// just at startup — every inbound SSH key exchange the keeper's embedded
/// russh server performs after restriction draws from it. (`/dev/null` is
/// *not* here — see [`KEEPER_SYSTEM_READWRITE`].)
#[cfg(not(target_os = "macos"))]
const KEEPER_SYSTEM_READ: &[&str] = &[
    "/lib",
    "/lib64",
    "/lib/x86_64-linux-gnu",
    "/lib/aarch64-linux-gnu",
    "/usr/lib",
    "/usr/lib64",
    "/usr/lib/x86_64-linux-gnu",
    "/usr/lib/aarch64-linux-gnu",
    "/etc/ld.so.cache",
    "/dev/urandom",
];

/// macOS equivalent of [`KEEPER_SYSTEM_READ`]. Derived from `nono profile
/// groups system_read_macos --json`'s own path list, narrowed to what a
/// dynamically-linked binary and its runtime crypto need rather than the
/// full 35-entry group.
///
/// First run against real workloads on 2026-12-06 (macOS 15.8.3 arm64, the
/// coding-agent matrix, `fix-macos-agent-baseline`): seven of eleven agents
/// ran on this list. `/usr/lib` grants `libicucore` but not its data in
/// `/usr/share/icu`, which a Bun binary such as Claude Code or opencode needs.
/// That stays out of the baseline: whoever needs it names it, an agent recipe
/// as `system_data = ["icu"]` and the Swift provider as its own grant. A
/// missing file under `/etc` was the run's other macOS gap; it is a metadata
/// rule, not a read grant (see [`KEEPER_SYSTEM_METADATA`]).
#[cfg(target_os = "macos")]
const KEEPER_SYSTEM_READ: &[&str] = &[
    "/usr/lib",
    "/System/Library",
    "/private/var/db/dyld",
    "/var/db/dyld",
    "/dev/urandom",
];

/// macOS only: paths whose own metadata a session may read, so a path
/// through them resolves, and nothing beneath them (`fix-macos-agent-baseline`
/// D2).
///
/// `/etc` is a symlink to `private/etc`, and Seatbelt checks reading the link
/// as `file-read-metadata` on the link itself. Nothing granted it, so every
/// path spelled `/etc/...` failed with `EPERM` before the lookup got as far
/// as `/private/etc`, and an optional configuration file read as forbidden
/// rather than missing: Codex stopped on `/etc/codex/requirements.toml` and
/// Crush on `/etc/crush/crush.json`, neither of which exists. Measured with
/// `sandbox-exec` under `(deny default)` on 2026-12-06: a missing name under
/// a denied *directory* (`/private/etc`, `/Library`, `/opt`) already fails
/// with `ENOENT`; under `/etc` it gave `EPERM` until this one link was
/// granted, after which it gave `ENOENT` while `cat /etc/hosts`,
/// `stat /etc/hosts` and `ls /etc` still gave `Operation not permitted`.
/// Granting the subtree's metadata as well also fixed it, and exposed every
/// file's size and times; the link alone is all the fix needs.
///
/// Linux needs none: the mount view has no such file, and the open fails
/// with `ENOENT` there already.
#[cfg(target_os = "macos")]
const KEEPER_SYSTEM_METADATA: &[&str] = &["/etc"];

#[cfg(not(target_os = "macos"))]
const KEEPER_SYSTEM_METADATA: &[&str] = &[];

/// Read+write baseline grants — separate from [`KEEPER_SYSTEM_READ`]
/// because these actually need both, discovered the same way both times:
/// own-policy-baseline granted them read-only and it worked anyway,
/// because nono-cli's still-active `system_write_linux` group separately
/// granted write access underneath, unnoticed. `use-nono-library` dropped
/// that group entirely (design.md Decision 5), which surfaced both gaps
/// live as an opaque "keeper refused to spawn" with nothing pointing at
/// the real cause.
///
/// - `/dev/pts` **and `/dev/ptmx`** (Linux): `devcroft shell`/pty
///   sessions (`keeper::pty::open_pty`, `libc::openpty`) — glibc's
///   `openpty` opens `/dev/ptmx`, and Landlock evaluates the *resolved*
///   target, so which of the two entries carries the grant depends on
///   what `/dev/ptmx` is on the host.
///
///   This listed only `/dev/pts` and justified it as "`/dev/ptmx` is
///   itself a symlink to `/dev/pts/ptmx` on this host (and every Linux
///   system checked)". The parenthetical was the tell: the systems
///   checked were all this project's own devcontainer, and that shape is
///   Docker's — Docker creates `/dev/ptmx` as a symlink into `/dev/pts`,
///   which resolves inside the existing grant. On a systemd host with a
///   devtmpfs `/dev` — GitHub's `ubuntu-latest` runners, and an ordinary
///   Ubuntu install — `/dev/ptmx` is a real character device at that
///   path, resolving to nothing under `/dev/pts`, so `openpty` was denied
///   and every pty session died. Non-pty sessions were unaffected, which
///   is why `tests/exec_up.rs` passed on exactly the runs
///   `tests/shell_up.rs` failed on. Fixed once on `main` (d26a9c9), lost
///   in the merge that took this branch's version of the file, and found
///   again by CI run 34823971268. This is the Landlock half; the mount
///   view's half is `fleet::mount::setup_dev`, which gives the sandbox
///   its own devpts instance and a `ptmx -> pts/ptmx` symlink rather than
///   binding either host path — measured, a single-file bind of the host's
///   ptmx cannot be opened at all (its doc has the kernel's reason).
///
///   Granting both covers both shapes and costs nothing on either: where
///   `/dev/ptmx` is a symlink the rule is redundant with `/dev/pts`, and
///   where it is a device node it is precisely the path `openpty` opens.
///   The macOS entry is `/dev/ptmx` alone (there is no `/dev/pts`), with
///   the pty *slave* handled by a pattern rule instead
///   (`policy::capability_set::grant_pty_slaves`).
/// - `/dev/null`: every session's `Stdio::null()` redirection
///   (`keeper::session::spawn_piped`/`spawn_pty`) opens it for *writing*
///   (stdout/stderr), not just reading — confirmed with a standalone
///   `Sandbox::apply_auto` + `std::process::Command` reproduction outside
///   this crate: `cmd.spawn()` itself failed with `Permission denied`
///   until this was `ReadWrite`, with the pty mechanics (`openpty`,
///   `setsid`, `TIOCSCTTY`, raw `dup2`+`execv`) all verified to work fine
///   in isolation first — the failure was specifically in
///   `std::process::Command::spawn()`'s own `Stdio::null()` handling.
#[cfg(not(target_os = "macos"))]
const KEEPER_SYSTEM_READWRITE: &[&str] = &["/dev/pts", "/dev/ptmx", "/dev/null"];

#[cfg(target_os = "macos")]
const KEEPER_SYSTEM_READWRITE: &[&str] = &["/dev/ptmx", "/dev/null"];

/// The signal isolation `extends: "default"` currently supplies as its
/// *only* effective contribution (own-policy-baseline design.md Decision
/// 4) — declared explicitly so it survives independently of `extends`
/// rather than being the single most easily lost property in the policy.
const SIGNAL_MODE: &str = "isolated";

/// Where a compiled rule came from, rendered as `manifest:<key>`,
/// `provider:<name>`, or `baseline`.
///
/// own-policy-baseline added a fourth variant, `BackendEnforced`, for
/// nono-cli's ~13 non-excluded policy groups reaching the backend outside
/// devcroft's own compiled rules. `use-nono-library` removed it: those
/// groups are a pure nono-cli concept (its own `policy.json` catalog),
/// invisible to the raw `nono` library the process tier now links
/// directly — there is nothing left for that origin to attribute
/// (design.md Decision 5, confirmed with the project owner).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    /// The project root (`remove-manifest-filesystem` D2): granted read-write
    /// by devcroft in every session policy, never from a manifest key.
    Workspace,
    Manifest(&'static str),
    Provider(&'static str),
    Baseline,
    /// A port devcroft chose for a `network.services.<name>.var` request
    /// (`add-port-allocation`): distinguishable from a declared one, since
    /// the user did not choose it and cannot predict it.
    Allocated,
    /// A fleet agent's whole clone, when its project is a subdirectory of
    /// the repository (`add-linux-agent-fleet` 3.7): the agent's own copy,
    /// granted so git works inside it. Never from a manifest, so not
    /// attributed to one.
    FleetClone,
    /// The CA bundle the provider's environment names, granted read-only so
    /// TLS works inside (`crate::trust_store`). Never from a manifest.
    TrustStore,
    /// `/proc`, read-only, where it is the sandbox's own: the fresh procfs of
    /// a PID namespace the sandbox has to itself, listing its processes and
    /// no one else's ([`CompiledPolicy::with_own_procfs`]). A fleet agent
    /// always; an `up` sandbox where the host allows (`add-up-pid-namespace`).
    PidNamespace,
    /// A file only the sandbox's view contains, naming its user:
    /// `/etc/passwd`, `/etc/group`, `/etc/hosts`
    /// ([`CompiledPolicy::with_identity`], `fleet::mount::Identity`).
    /// Written by devcroft, never bound from the host.
    Identity,
    /// The store root of the user's tooling layer, read-only, tagged with the
    /// provider that resolved it (`crate::tooling`, `add-agent-workload`).
    /// Never from a manifest: the layer is the user's, not the project's.
    Tools(&'static str),
    /// A host the egress proxy injects a brokered credential for
    /// (`[[credentials.broker]]`, `add-agent-workload` 4b.6). From the
    /// user's configuration, never the manifest, and never the value.
    CredentialBroker,
    /// Rules added for the selected agent package (`add-agent-packages`):
    /// its read-only object, sandbox `HOME`, active API hosts, and
    /// agent-only `[launch.env]` names.
    Agent(&'static str),
    /// devcroft's own runtime, read-only, at the generation the sandbox
    /// started with (`add-own-userland`): the directory of links to the
    /// runtime's utilities. Never from a manifest or a provider.
    Runtime(u32),
    /// An opt-in, data-only host macOS SDK grant resolved by devcroft
    /// itself (`add-pixi-macos-sdkroot`, `remove-manifest-filesystem` D1).
    HostMacosSdk,
    /// The sandbox's own Homebrew prefix `/opt/zb/<id>`, read-write
    /// (`crate::brew_prefix`, research-only `research-brew` feature).
    /// Never from a manifest or a provider.
    BrewPrefix,
    /// One of brew's pinned hosts (`crate::brew_prefix::HOSTS`), allowed by
    /// default in a sandbox with a brew prefix unless the manifest sets
    /// `[network] brew = false` (`add-brew-package-layer` D8).
    BrewNetwork,
    /// macOS: the locale tables `libSystem`'s `setlocale` reads,
    /// `/usr/share/locale`, read-only in every sandbox, for the session
    /// locale `up` resolves (`add-session-locale` D4). Never from a manifest
    /// or a provider.
    EnvLocale,
    /// A grant or host of the confined materialization context
    /// (`add-confined-materialization` C3): a host named by the lock
    /// (`materialization:<provider>`), or one a backend is measured to
    /// need beyond it (`materialization:<provider>:<backend>`). Never from
    /// a manifest, and never reaches a session.
    Materialization {
        provider: &'static str,
        backend: Option<&'static str>,
    },
}

/// Serialized as its displayed form (`manifest:filesystem.allow`,
/// `provider:nix`, `baseline`, `allocated`), for the policy artifact
/// `up` writes where its own sandbox can read it
/// (`fix-silent-policy-degradation`), so the file reads the way
/// `policy --render` does.
impl serde::Serialize for Origin {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

/// The inverse of `Serialize`. The two `&'static str` payloads are leaked
/// from the parsed string: an origin key is a short literal, read once per
/// distinct key by a short-lived `why` or `policy --render`, so the cost is
/// bounded by the artifact's size, and the alternative is changing a type
/// every compile path uses.
impl<'de> serde::Deserialize<'de> for Origin {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let text = <String as serde::Deserialize>::deserialize(d)?;
        let leak = |s: &str| -> &'static str { Box::leak(s.to_owned().into_boxed_str()) };
        match text.as_str() {
            "workspace" => Ok(Origin::Workspace),
            "baseline" => Ok(Origin::Baseline),
            "allocated" => Ok(Origin::Allocated),
            "fleet:clone" => Ok(Origin::FleetClone),
            "trust-store" => Ok(Origin::TrustStore),
            "pid-namespace" => Ok(Origin::PidNamespace),
            "identity" => Ok(Origin::Identity),
            "credential:broker" => Ok(Origin::CredentialBroker),
            "host:macos-sdk" => Ok(Origin::HostMacosSdk),
            "brew:prefix" => Ok(Origin::BrewPrefix),
            "brew:network" => Ok(Origin::BrewNetwork),
            "env:locale" => Ok(Origin::EnvLocale),
            t => match (
                t.strip_prefix("manifest:"),
                t.strip_prefix("provider:"),
                t.strip_prefix("tools:"),
                t.strip_prefix("agent:"),
            ) {
                (Some(key), _, _, _) => Ok(Origin::Manifest(leak(key))),
                (_, Some(name), _, _) => Ok(Origin::Provider(leak(name))),
                (_, _, Some(name), _) => Ok(Origin::Tools(leak(name))),
                (_, _, _, Some(name)) if !name.is_empty() => Ok(Origin::Agent(leak(name))),
                _ => match (
                    t.strip_prefix("runtime:gen-").map(str::parse),
                    t.strip_prefix("materialization:"),
                ) {
                    (Some(Ok(generation)), _) => Ok(Origin::Runtime(generation)),
                    (_, Some(rest)) if !rest.is_empty() => {
                        let (provider, backend) = match rest.split_once(':') {
                            Some((p, b)) => (p, Some(leak(b))),
                            None => (rest, None),
                        };
                        Ok(Origin::Materialization {
                            provider: leak(provider),
                            backend,
                        })
                    }
                    _ => Err(serde::de::Error::custom(format!("unknown origin {t:?}"))),
                },
            },
        }
    }
}

fn signal_mode() -> &'static str {
    SIGNAL_MODE
}

impl std::fmt::Display for Origin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Origin::Workspace => write!(f, "workspace"),
            Origin::Manifest(key) => write!(f, "manifest:{key}"),
            Origin::Provider(name) => write!(f, "provider:{name}"),
            Origin::Baseline => write!(f, "baseline"),
            Origin::Allocated => write!(f, "allocated"),
            Origin::FleetClone => write!(f, "fleet:clone"),
            Origin::TrustStore => write!(f, "trust-store"),
            Origin::PidNamespace => write!(f, "pid-namespace"),
            Origin::Identity => write!(f, "identity"),
            Origin::Tools(provider) => write!(f, "tools:{provider}"),
            Origin::CredentialBroker => write!(f, "credential:broker"),
            Origin::Agent(recipe) => write!(f, "agent:{recipe}"),
            Origin::HostMacosSdk => write!(f, "host:macos-sdk"),
            Origin::BrewPrefix => write!(f, "brew:prefix"),
            Origin::BrewNetwork => write!(f, "brew:network"),
            Origin::EnvLocale => write!(f, "env:locale"),
            Origin::Runtime(generation) => write!(f, "runtime:gen-{generation}"),
            Origin::Materialization {
                provider,
                backend: None,
            } => write!(f, "materialization:{provider}"),
            Origin::Materialization {
                provider,
                backend: Some(backend),
            } => write!(f, "materialization:{provider}:{backend}"),
        }
    }
}

impl Origin {
    /// Whether filesystem read grants carrying this origin also allow
    /// `process-exec*` on macOS (`scope_exec_to_read_grants`).
    pub fn is_executable(&self) -> bool {
        !matches!(self, Origin::HostMacosSdk)
    }
}

/// Returns an interned `'static` string slice for dynamic origin tags (e.g.
/// `Origin::Agent(leak_origin_name(&recipe))`) without leaking on repeated calls.
pub fn leak_origin_name(name: &str) -> &'static str {
    use std::collections::HashSet;
    use std::sync::{Mutex, OnceLock};
    static INTERNED: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();
    let set = INTERNED.get_or_init(|| Mutex::new(HashSet::new()));
    let mut guard = set.lock().expect("origin intern mutex");
    if let Some(&existing) = guard.get(name) {
        return existing;
    }
    let leaked: &'static str = Box::leak(name.to_owned().into_boxed_str());
    guard.insert(leaked);
    leaked
}

/// A single compiled value (path or domain) paired with the rule that
/// produced it, for `policy --render` and `why` to trace back to.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AnnotatedValue {
    pub value: String,
    pub origin: Origin,
}

impl AnnotatedValue {
    fn new(value: impl Into<String>, origin: Origin) -> Self {
        AnnotatedValue {
            value: value.into(),
            origin,
        }
    }
}

/// A compiled loopback port paired with the rule that produced it — the
/// same role [`AnnotatedValue`] plays for paths and domains. A separate
/// type rather than making that one generic: ports are the only
/// non-string rule devcroft compiles, and a type parameter would ripple
/// through every existing call site to buy nothing here.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AnnotatedPort {
    pub value: u16,
    pub origin: Origin,
}

/// The manifest compiled into policy rules, still carrying origin
/// annotations. [`CapabilityPlan::to_capability_set`] projects this down
/// to the `nono` library's `CapabilitySet` the process tier applies to
/// itself.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CompiledPolicy {
    pub sandbox_name: String,
    pub filesystem_allow: Vec<AnnotatedValue>,
    pub filesystem_read: Vec<AnnotatedValue>,
    pub filesystem_deny: Vec<AnnotatedValue>,
    /// The sandbox's own macOS temp directory, exempt from the managed
    /// temp tree's denial. Its read-write grant is recorded separately.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_temp: Option<String>,
    /// Directories no process inside may write, even where a grant around
    /// them is read-write: the sandbox's own artifact directory, inside the
    /// project root (`add-sandbox-identity` D4). Absolute paths, only from
    /// `up` itself. Read-only mounts on Linux, a write denial after every
    /// grant on macOS.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub filesystem_write_deny: Vec<AnnotatedValue>,
    /// The directories inside those that the denial leaves alone. Never a
    /// grant: writable only where `filesystem_allow` says so.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub filesystem_write_except: Vec<AnnotatedValue>,
    /// Paths whose own metadata a session may read, so a path through them
    /// resolves: the path itself, never what lies beneath it, its contents
    /// or a listing (`fix-macos-agent-baseline` D3). Not a read grant: exec
    /// scoping and the Linux mount view never see it, and `why` keeps
    /// answering from the grant lists. macOS only, from
    /// `KEEPER_SYSTEM_METADATA`; empty on Linux, and rendered on both.
    ///
    /// Skipped when empty, and defaulted when absent, so an artifact from
    /// before the list existed reads as a policy without one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub filesystem_metadata: Vec<AnnotatedValue>,
    pub network_block: bool,
    pub network_allow_domain: Vec<AnnotatedValue>,
    /// Loopback TCP ports the sandbox may bind and connect on. Governed
    /// by `network.ports`, independently of `network_block` — the two
    /// answer different questions (outbound egress vs local listeners),
    /// which is why a deny-all sandbox can still run a dev server.
    pub network_ports: Vec<AnnotatedPort>,
    /// `network.loopback = "any"` (`allow-loopback-ephemeral-ports`): every
    /// loopback TCP port, bind and connect, origin `manifest:network.loopback`.
    /// Only ever honoured inside a network namespace of the sandbox's own,
    /// which `up` verifies and otherwise refuses — see
    /// [`CapabilityPlan::to_capability_set`] for what it compiles to.
    ///
    /// Skipped when false, so a manifest without the key serializes exactly
    /// as it did before the key existed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub network_loopback_any: bool,
    /// `network.services.<name>.var` requests, as (service, variable), and
    /// the port each was allocated once `up` has recorded one
    /// (`add-port-allocation`). `None` is pending: before the first `up`,
    /// after `rm`, or where the sandbox has its own namespace and nothing is
    /// allocated. Empty when the manifest requests nothing.
    pub allocations: Vec<(String, String, Option<u16>)>,
    /// The egress proxy's bound port, when domain filtering is active.
    /// Folded in post-hoc by `with_proxy_port` — like a provider's store
    /// grants, this can only be known by actually binding a socket at
    /// `up`, never from the manifest alone, so it has no place in
    /// [`compile`]'s pure projection. `Some` if and only if `up` started
    /// the proxy for this sandbox (`network.default = "deny"` and
    /// `network.allow` non-empty); `None` leaves the existing binary
    /// block/allow-all path in [`CapabilityPlan::to_capability_set`]
    /// untouched, so a sandbox with no domain filtering never spins up a
    /// proxy it doesn't need.
    pub network_proxy_port: Option<u16>,
    /// Pathname unix sockets this sandbox must be able to **bind and
    /// connect** itself, folded in post-hoc by [`Self::with_unix_socket_bind`]
    /// for the same reason `network_proxy_port` is: the path depends on
    /// where the project lives, which `compile`'s pure projection cannot
    /// know.
    ///
    /// **Only macOS consumes this, and only because Seatbelt classifies
    /// AF_UNIX as network activity** (`add-macos-unix-socket-scoping`).
    /// A `network.default = "deny"` sandbox there gets `(deny network*)`,
    /// which covers `bind(2)` on a unix socket as well as `connect(2)` —
    /// so the service supervisor could not create its own control socket
    /// even though the socket sits inside the granted project root, and
    /// every declared service died with the supervisor never starting.
    /// Filesystem grants do not authorize it: the two are orthogonal
    /// layers in the backend library, measured.
    ///
    /// Linux needs nothing here — Landlock mediates no AF_UNIX operation
    /// at all, and the mount view already contains the project root — so
    /// this list is compiled on both platforms (it is rendered, and
    /// `policy --render` must not differ from what the backend gets) but
    /// consumed only where it means something.
    pub unix_socket_bind: Vec<AnnotatedValue>,
    /// The hosts the egress proxy injects a brokered credential for, each
    /// rendered with its header and variables, origin `credential:broker`
    /// (`add-agent-workload` 4b.6). Folded in by [`Self::with_brokers`] at
    /// `up`, since they come from the user's configuration, not the
    /// manifest. Nothing in the backend profile corresponds: brokering is
    /// the proxy's, and the host's egress is still `network.allow`'s.
    ///
    /// Skipped when empty, so a policy without brokers serializes exactly
    /// as it did before brokering existed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub credentials_broker: Vec<AnnotatedValue>,
    /// Agent `[launch.env]` variable names delivered exclusively to agent
    /// processes (`add-agent-packages`, origin `agent:<recipe>`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub agent_launch_env: Vec<AnnotatedValue>,
    /// macOS services this context may not look up (`mach-lookup`), so a
    /// process that links a keychain store cannot reach the keychain
    /// (`add-confined-materialization` C2). Only the materialization
    /// context sets it; Linux has no counterpart and ignores it, but it is
    /// rendered on both, like `unix_socket_bind`.
    ///
    /// Skipped when empty, so every other policy serializes as before.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mach_lookup_deny: Vec<AnnotatedValue>,
    /// macOS `mach-lookup` global names re-allowed over the library's own
    /// keychain denial, which `nono` emits for every profile: only the
    /// materialization context of an installer whose TLS needs them (mise's
    /// `SecurityServer`, `add-confined-materialization` C2). Emitted before
    /// [`Self::mach_lookup_deny`], so a name in both stays denied.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mach_lookup_allow: Vec<AnnotatedValue>,
    /// The backend setting `extends: "default"` used to supply implicitly
    /// under the exec-based process tier — see `SIGNAL_MODE`. Still
    /// meaningful under `use-nono-library`: `CapabilitySet::set_signal_mode`
    /// takes the same value directly.
    /// Not read back from an artifact: it is the constant `SIGNAL_MODE`
    /// in every compiled policy, and a `&'static str` field cannot be
    /// deserialized from input that does not itself live forever.
    #[serde(skip_deserializing, default = "signal_mode")]
    pub signal_mode: &'static str,
    /// Paths whose contents are completely masked from the sandbox
    /// (`add-manifest-approval` D9): `devcroft.toml` and `.devcroft/checkout-id`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub filesystem_mask: Vec<AnnotatedValue>,
    /// Existing paths protected read-only in an untrusted checkout
    /// (`add-manifest-approval` D11): `.git/config`, `.git/hooks/`,
    /// `.git/config.worktree`, worktree `.git` pointer, and workspace hook
    /// directories/commands referenced by Git config.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub filesystem_readonly_protect: Vec<AnnotatedValue>,
    /// Manifest keys not applied because the checkout is untrusted
    /// (`add-manifest-approval` D5).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_applied: Vec<AnnotatedNotApplied>,
    /// `[provisioning.network] allow` carried in the compiled policy artifact
    /// so in-sandbox `why --host --provisioning` never reads `devcroft.toml`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub provisioning_network_allow: Vec<String>,
    /// Who the sandbox runs as. Reporting, not a rule, like `base_runtime`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_identity: Option<crate::identity::SandboxIdentity>,
    /// Where shell and userland resolve in this sandbox
    /// (`add-runtime-provenance`), folded in by [`Self::with_base_runtime`]
    /// at `up` once the view is decided. Reporting, not a rule: nothing in
    /// the backend profile corresponds, and [`Self::to_capability_plan`]
    /// ignores it. Skipped when absent, so a policy without one serializes
    /// exactly as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_runtime: Option<crate::runtime::provenance::Record>,
}

/// A manifest key cleared during admission of an untrusted checkout
/// (`add-manifest-approval` D5).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AnnotatedNotApplied {
    pub key: String,
    pub summary: String,
    pub origin: Origin,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hosts: Vec<String>,
}

/// Compile `effective` (sanitized by admission) plus manifest & untrusted Git
/// protections into a [`CompiledPolicy`] (`add-manifest-approval`).
pub fn compile_effective(effective: &crate::trust::EffectiveManifest) -> CompiledPolicy {
    let mut compiled = compile(&effective.manifest);
    compiled.provisioning_network_allow = effective.manifest.provisioning.network.allow.clone();
    compiled.not_applied = effective
        .not_applied
        .iter()
        .map(|na| {
            let key: &'static str = Box::leak(na.key.clone().into_boxed_str());
            AnnotatedNotApplied {
                key: na.key.clone(),
                summary: na.summary.clone(),
                origin: Origin::Manifest(key),
                hosts: na.hosts.clone(),
            }
        })
        .collect();
    for p in crate::trust::manifest_protected_paths(&effective.project_root) {
        compiled.filesystem_mask.push(AnnotatedValue::new(
            p.to_string_lossy().into_owned(),
            Origin::Baseline,
        ));
    }
    compiled
}

/// Compile `manifest` plus baseline denials into a [`CompiledPolicy`].
///
/// Deterministic: identical manifests always produce identically-ordered
/// output, since manifest lists preserve TOML order and baseline entries
/// are appended in the fixed order of `SENSITIVE_PATHS`.
pub fn compile(manifest: &Manifest) -> CompiledPolicy {
    let mut filesystem_allow: Vec<AnnotatedValue> =
        vec![AnnotatedValue::new(".", Origin::Workspace)];
    let mut filesystem_read: Vec<AnnotatedValue> = Vec::new();
    // `add-session-locale` D4: the session locale's tables. Every macOS
    // program links the host's `libSystem`, which reads them; without them
    // no locale but `C` loads, `C.UTF-8` included.
    if cfg!(target_os = "macos") {
        filesystem_read.push(AnnotatedValue::new(
            crate::locale::MACOS_LOCALE_DIR,
            Origin::EnvLocale,
        ));
    }
    let mut filesystem_deny: Vec<AnnotatedValue> =
        vec![AnnotatedValue::new(DEVCROFT_DATA_DIR, Origin::Baseline)];

    for sensitive in SENSITIVE_PATHS {
        filesystem_deny.push(AnnotatedValue::new(*sensitive, Origin::Baseline));
    }

    let network_allow_domain: Vec<AnnotatedValue> = manifest
        .network
        .allow
        .iter()
        .map(|d| AnnotatedValue::new(d.clone(), Origin::Manifest("network.allow")))
        .collect();

    let mut network_ports: Vec<AnnotatedPort> = manifest
        .network
        .ports
        .iter()
        .map(|p| AnnotatedPort {
            value: *p,
            origin: Origin::Manifest("network.ports"),
        })
        .collect();
    // A service's declared port is a port it binds, so it is granted like
    // one in `ports`, with its own origin. Not twice: a port already listed
    // there keeps that rule. Nothing is added when the table is absent, so
    // a manifest without it compiles exactly as before.
    for port in manifest.network.services.values().filter_map(|s| s.port) {
        if !network_ports.iter().any(|p| p.value == port) {
            network_ports.push(AnnotatedPort {
                value: port,
                origin: Origin::Manifest("network.services"),
            });
        }
    }

    // What system_read_linux_core/macos used to grant implicitly, replaced
    // with only what the keeper itself needs — see [`KEEPER_SYSTEM_READ`].
    // Project code gets none of this: its toolchain comes from the
    // provider's closure, never the host.
    filesystem_read.extend(
        KEEPER_SYSTEM_READ
            .iter()
            .map(|p| AnnotatedValue::new(*p, Origin::Baseline)),
    );
    // Pty allocation needs read+write, not read-only — see
    // [`KEEPER_SYSTEM_READWRITE`]'s doc comment for why this is separate.
    filesystem_allow.extend(
        KEEPER_SYSTEM_READWRITE
            .iter()
            .map(|p| AnnotatedValue::new(*p, Origin::Baseline)),
    );
    if cfg!(target_os = "linux") {
        filesystem_allow.push(AnnotatedValue::new("/tmp", Origin::Baseline));
    }

    CompiledPolicy {
        sandbox_name: manifest.sandbox.name.clone(),
        filesystem_allow,
        filesystem_read,
        filesystem_deny,
        local_temp: None,
        network_block: manifest.network.default == NetworkDefault::Deny,
        network_allow_domain,
        network_ports,
        network_loopback_any: manifest.network.loopback == crate::config::NetworkLoopback::Any,
        allocations: manifest
            .network
            .services
            .iter()
            .filter_map(|(name, s)| Some((name.clone(), s.var.clone()?, None)))
            .collect(),
        network_proxy_port: None,
        // Empty from the manifest alone: every entry is folded in by `up`
        // once it knows where the socket will live.
        unix_socket_bind: Vec::new(),
        filesystem_write_deny: Vec::new(),
        filesystem_write_except: Vec::new(),
        filesystem_metadata: KEEPER_SYSTEM_METADATA
            .iter()
            .map(|p| AnnotatedValue::new(*p, Origin::Baseline))
            .collect(),
        filesystem_mask: Vec::new(),
        filesystem_readonly_protect: Vec::new(),
        not_applied: Vec::new(),
        provisioning_network_allow: manifest.provisioning.network.allow.clone(),
        credentials_broker: Vec::new(),
        agent_launch_env: Vec::new(),
        mach_lookup_deny: Vec::new(),
        mach_lookup_allow: Vec::new(),
        signal_mode: SIGNAL_MODE,
        base_runtime: None,
        sandbox_identity: None,
    }
}

/// Which macOS keychain services the materialization context denies
/// (`add-confined-materialization` C2, measured in its
/// `evidence/confined-install-macos-arm64.json`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeychainDenial {
    /// Every keychain service. For an installer that links a keychain store
    /// and checks certificates without them (pixi).
    All,
    /// Only the data-protection keychain and the security agent. For an
    /// installer whose TLS needs `SecurityServer` and `trustd`, admitted
    /// only because it links no keychain store (mise).
    DataProtectionOnly,
}

impl KeychainDenial {
    /// The `mach-lookup` global names re-allowed over `nono`'s keychain
    /// denial, which covers `SecurityServer`, `securityd`, `keychaind`,
    /// `secd` and `security.agent` in every profile.
    pub fn allowed(self) -> &'static [&'static str] {
        match self {
            KeychainDenial::All => &[],
            KeychainDenial::DataProtectionOnly => &["com.apple.SecurityServer"],
        }
    }

    /// The `mach-lookup` global names denied.
    pub fn services(self) -> &'static [&'static str] {
        match self {
            KeychainDenial::All => &[
                "com.apple.SecurityServer",
                "com.apple.securityd",
                "com.apple.secd",
                "com.apple.security.agent",
            ],
            KeychainDenial::DataProtectionOnly => &["com.apple.secd", "com.apple.security.agent"],
        }
    }
}

/// Everything [`CompiledPolicy::for_materialization`] grants beyond the
/// baseline. Absolute paths and bare host names, all decided by `up`.
#[derive(Debug, Clone)]
pub struct MaterializationGrants {
    pub provider: &'static str,
    /// The object being built, at its final path and unpublished until its
    /// receipt exists: the only directory written, with the installer's
    /// isolated `HOME`, cache and state inside it.
    pub staging: String,
    /// Its scoped temporary directory.
    pub temp: String,
    /// The staged byte copies of the project's inputs.
    pub inputs: Vec<String>,
    /// The provider binary, resolved and recorded at `up`.
    pub installer: String,
    /// devcroft's runtime directory, with its generation.
    pub runtime: Option<(u32, String)>,
    /// The host loader and libc family the installer and what it runs need.
    pub host_libraries: Vec<String>,
    /// Host executables the installer runs itself, measured per provider and
    /// platform: pixi's `/usr/bin/codesign` on macOS, which re-signs each
    /// Mach-O file it links. The installer's only; never a session's.
    pub host_files: Vec<String>,
    /// The host's system CA bundle, for an installer whose TLS reads it
    /// (pixi on Linux, measured), with origin `trust-store`.
    pub trust_store: Vec<String>,
    /// The project directory, read-only, only when the lock has editable or
    /// path dependencies (C5).
    pub project_read: Option<String>,
    /// Hosts named by URLs in the selected lock entries.
    pub lock_hosts: Vec<String>,
    /// Hosts a backend is measured to need beyond the lock, with the backend.
    pub backend_hosts: Vec<(&'static str, String)>,
    /// Hosts a `[[credentials.broker]]` entry the lock needs covers.
    pub broker_hosts: Vec<String>,
    pub keychain: KeychainDenial,
}

impl CompiledPolicy {
    pub fn with_local_temp(mut self, path: &std::path::Path) -> Self {
        let path = path.to_string_lossy().into_owned();
        self.filesystem_allow
            .push(AnnotatedValue::new(path.clone(), Origin::Baseline));
        self.local_temp = Some(path);
        self
    }

    /// Fold in the read-only store grants a provider resolved at the last
    /// `up` (recorded in `lifecycle::state::Meta`), tagged with the given
    /// provider name's origin. Deliberately not part of [`compile`]: that
    /// function's own doc comment guarantees it is a pure, deterministic
    /// function of the manifest alone, and a provider's grants can only be
    /// known by actually running the provider (`flox activate`/`nix
    /// develop`) — something `compile` never does and `policy --render`/
    /// `why` still don't do live. This just merges in whatever was
    /// recorded the last time something *did* run it, so those commands
    /// can show grants that are otherwise invisible to them (found while
    /// implementing add-nix-provider: `Origin::Provider` existed but had
    /// no caller — `policy --render` never showed a provider's store
    /// grants for any provider, flox included).
    pub fn with_provider_grants(mut self, provider: &'static str, grants: &[String]) -> Self {
        self.filesystem_read.extend(
            grants
                .iter()
                .map(|g| AnnotatedValue::new(g.clone(), Origin::Provider(provider))),
        );
        self
    }

    /// `/proc`, read-only, for a sandbox whose procfs is its own.
    ///
    /// **Measured (`add-agent-workload` 6.3):** Claude Code is a Bun binary
    /// that aborts in 3 ms without `/proc/self/{maps,cgroup,stat}` and
    /// `/proc/stat`; Landlock refused every one. A rule on `/proc/self` does
    /// nothing, since it binds the pid directory of the process that adds it.
    /// So the grant is `/proc` whole, which is only narrow where procfs lists
    /// the sandbox's processes alone: under `fleet::init`, PID 1 of a new PID
    /// namespace mounts a fresh procfs before the rules are built, so the rule
    /// lands on that instance. Called for every fleet agent, and by `up` only
    /// when it starts the keeper that way. **Never for a sandbox on the
    /// host's procfs**, where it would expose every same-user process's
    /// `/proc/<pid>/environ` (`add-up-pid-namespace` D4).
    pub fn with_own_procfs(mut self) -> Self {
        self.filesystem_read
            .push(AnnotatedValue::new("/proc", Origin::PidNamespace));
        self
    }

    /// The files `fleet::mount::Identity` writes into the view, read-only,
    /// with origin `identity`: Landlock binds rules to inodes, so a file
    /// only the view contains still needs one for the keeper to read it.
    pub fn with_identity<P: AsRef<std::path::Path>>(mut self, paths: &[P]) -> Self {
        self.filesystem_read.extend(paths.iter().map(|p| {
            AnnotatedValue::new(p.as_ref().to_string_lossy().into_owned(), Origin::Identity)
        }));
        self
    }

    /// An opt-in, data-only macOS SDK read grant (`add-pixi-macos-sdkroot`),
    /// non-executable (`Origin::HostMacosSdk`).
    pub fn with_macos_sdk_grant(mut self, path: impl Into<String>) -> Self {
        self.filesystem_read
            .push(AnnotatedValue::new(path, Origin::HostMacosSdk));
        self
    }

    /// The sandbox's Homebrew prefix, read-write, with origin `brew:prefix`
    /// (`crate::brew_prefix`). Read-write grants also allow exec.
    pub fn with_brew_prefix(mut self, path: impl Into<String>) -> Self {
        self.filesystem_allow
            .push(AnnotatedValue::new(path, Origin::BrewPrefix));
        self
    }

    /// devcroft's runtime directory, read-only, with origin
    /// `runtime:gen-N` (`add-own-userland` 3.1). Its own grant, never
    /// borrowed from the project root's: a manifest that does not grant
    /// `.` must still get the runtime.
    pub fn with_runtime(mut self, dir: &std::path::Path, generation: u32) -> Self {
        self.filesystem_read.push(AnnotatedValue::new(
            dir.to_string_lossy().into_owned(),
            Origin::Runtime(generation),
        ));
        self
    }

    /// The sandbox's artifact directory, not writable from inside, except
    /// what the sandbox itself keeps there (`add-sandbox-identity` D4).
    fn with_read_only_artifacts(mut self, artifact_dir: &std::path::Path) -> Self {
        let value = |p: std::path::PathBuf| {
            AnnotatedValue::new(p.to_string_lossy().into_owned(), Origin::Baseline)
        };
        self.filesystem_write_deny
            .push(value(artifact_dir.to_path_buf()));
        let mut except = vec!["home", crate::services::RUN_DIR];
        // `.devcroft/swift/cache` is the swift provider's, in whatever
        // sandbox: one named `swift` has it inside its own directory.
        if artifact_dir.ends_with("swift") {
            except.push("cache");
        }
        self.filesystem_write_except
            .extend(except.into_iter().map(|d| value(artifact_dir.join(d))));
        self
    }

    /// Immutable runtime object directory under
    /// `~/.local/share/devcroft-artifacts/runtime/<id>` and its minimal host
    /// loader/libc dependencies, read-only with origin `runtime:gen-N`
    /// (`pin-runtime-artifact-binary`).
    pub fn with_runtime_object(
        mut self,
        object_dir: &std::path::Path,
        host_libraries: &[String],
        generation: u32,
    ) -> Self {
        self.filesystem_read.push(AnnotatedValue::new(
            object_dir.to_string_lossy().into_owned(),
            Origin::Runtime(generation),
        ));
        self.filesystem_read.extend(
            host_libraries
                .iter()
                .map(|p| AnnotatedValue::new(p.clone(), Origin::Runtime(generation))),
        );
        self
    }

    /// Every directory of devcroft's runtime under `artifact_dir`: the
    /// utilities, the namespace, and the exec redirect where one is used.
    pub fn with_runtime_dirs(
        self,
        artifact_dir: &std::path::Path,
        generation: u32,
        redirect: bool,
    ) -> Self {
        let out = self
            .with_read_only_artifacts(artifact_dir)
            .with_runtime(&artifact_dir.join(crate::runtime::DIR), generation)
            .with_runtime(
                &artifact_dir.join(crate::runtime::namespace::DIR),
                generation,
            );
        if redirect {
            out.with_runtime(
                &artifact_dir.join(crate::runtime::redirect::DIR),
                generation,
            )
        } else {
            out
        }
    }

    /// The tooling layer's store root, read-only, with origin
    /// `tools:<provider>` (`crate::tooling`). Added even where a provider
    /// grant already covers the same path: the duplicate adds no access, and
    /// it is what makes the layer visible in `policy --render`.
    pub fn with_tools_grants(mut self, provider: &'static str, grants: &[String]) -> Self {
        self.filesystem_read.extend(
            grants
                .iter()
                .map(|g| AnnotatedValue::new(g.clone(), Origin::Tools(provider))),
        );
        self
    }

    /// Add read-only Git protection paths for an untrusted checkout
    /// (`add-manifest-approval` D11).
    pub fn with_readonly_protect(mut self, paths: &[std::path::PathBuf]) -> Self {
        for p in paths {
            let s = p.to_string_lossy().into_owned();
            if !self
                .filesystem_readonly_protect
                .iter()
                .any(|v| v.value == s)
            {
                self.filesystem_readonly_protect
                    .push(AnnotatedValue::new(s, Origin::Baseline));
            }
        }
        self
    }

    /// Who the sandbox runs as, for rendering.
    pub fn with_sandbox_identity(mut self, id: crate::identity::SandboxIdentity) -> Self {
        self.sandbox_identity = Some(id);
        self
    }

    /// The base-runtime provenance record `up` computed, for rendering.
    pub fn with_base_runtime(mut self, record: Option<crate::runtime::provenance::Record>) -> Self {
        self.base_runtime = record;
        self
    }

    /// The CA bundles `crate::trust_store` resolved, read-only.
    pub fn with_trust_store(mut self, grants: &[String]) -> Self {
        self.filesystem_read.extend(
            grants
                .iter()
                .map(|g| AnnotatedValue::new(g.clone(), Origin::TrustStore)),
        );
        self
    }

    /// Whether this policy calls for the egress proxy at all: `up` checks
    /// this *before* binding a socket, so a sandbox with domain filtering
    /// off never pays for a proxy process it has nothing to filter.
    /// The provisioning context's policy (`sandbox-provisioning` P2): this
    /// one's filesystem, with its network replaced by the manifest's
    /// `[provisioning.network]` and nothing inherited from the runtime's.
    /// Blocked, with `allow` reachable only through a proxy of its own
    /// (`with_proxy_port` once one is running), and no listener ports or
    /// allocations, which belong to the sandbox's services, not to the
    /// script that prepares it.
    pub fn for_provisioning(&self, allow: &[String]) -> CompiledPolicy {
        CompiledPolicy {
            network_block: true,
            network_allow_domain: allow
                .iter()
                .map(|d| {
                    AnnotatedValue::new(d.clone(), Origin::Manifest("provisioning.network.allow"))
                })
                .collect(),
            network_ports: Vec::new(),
            network_loopback_any: false,
            allocations: Vec::new(),
            network_proxy_port: None,
            // The provisioning proxy brokers nothing (`proxy::spawn_at`
            // gets no routes for it).
            credentials_broker: Vec::new(),
            ..self.clone()
        }
    }

    /// The confined materialization context's policy
    /// (`add-confined-materialization` C1–C3): this policy's baseline rules
    /// only, so its denials still win, plus exactly what installing needs.
    /// Nothing the manifest, the provider's runtime grants or the tooling
    /// layer granted the sandbox is carried over. Network is blocked except
    /// the derived hosts, reachable only through a proxy of its own
    /// (`with_proxy_port` once one runs). No listener ports, allocations or
    /// write denials: those belong to the sandbox, not to its installer.
    pub fn for_materialization(&self, grants: &MaterializationGrants) -> CompiledPolicy {
        let baseline = |list: &[AnnotatedValue]| -> Vec<AnnotatedValue> {
            list.iter()
                .filter(|a| a.origin == Origin::Baseline)
                .cloned()
                .collect()
        };
        let provider = grants.provider;
        let ours = Origin::Materialization {
            provider,
            backend: None,
        };
        let mut filesystem_allow = baseline(&self.filesystem_allow);
        filesystem_allow.push(AnnotatedValue::new(grants.staging.clone(), ours.clone()));
        filesystem_allow.push(AnnotatedValue::new(grants.temp.clone(), ours.clone()));

        let mut filesystem_read = baseline(&self.filesystem_read);
        filesystem_read.extend(
            grants
                .inputs
                .iter()
                .map(|p| AnnotatedValue::new(p.clone(), ours.clone())),
        );
        filesystem_read.push(AnnotatedValue::new(
            grants.installer.clone(),
            Origin::Provider(provider),
        ));
        if let Some((generation, dir)) = &grants.runtime {
            filesystem_read.push(AnnotatedValue::new(
                dir.clone(),
                Origin::Runtime(*generation),
            ));
        }
        filesystem_read.extend(
            grants
                .host_libraries
                .iter()
                .chain(&grants.host_files)
                .map(|p| AnnotatedValue::new(p.clone(), Origin::Provider(provider))),
        );
        filesystem_read.extend(
            grants
                .trust_store
                .iter()
                .map(|p| AnnotatedValue::new(p.clone(), Origin::TrustStore)),
        );
        if let Some(project) = &grants.project_read {
            filesystem_read.push(AnnotatedValue::new(project.clone(), ours.clone()));
        }

        // Every credential path, including one the manifest granted the
        // sandbox: `compile` leaves those out of its baseline, and that grant
        // is the sandbox's, never the installer's.
        let mut filesystem_deny = baseline(&self.filesystem_deny);
        for sensitive in SENSITIVE_PATHS {
            if !filesystem_deny.iter().any(|d| d.value == *sensitive) {
                filesystem_deny.push(AnnotatedValue::new(*sensitive, Origin::Baseline));
            }
        }

        let mut network_allow_domain: Vec<AnnotatedValue> = Vec::new();
        let mut allow = |host: &str, origin: Origin| {
            if !network_allow_domain.iter().any(|a| a.value == host) {
                network_allow_domain.push(AnnotatedValue::new(host, origin));
            }
        };
        for host in &grants.lock_hosts {
            allow(host, ours.clone());
        }
        for (backend, host) in &grants.backend_hosts {
            allow(
                host,
                Origin::Materialization {
                    provider,
                    backend: Some(backend),
                },
            );
        }
        for host in &grants.broker_hosts {
            allow(host, Origin::CredentialBroker);
        }

        CompiledPolicy {
            sandbox_name: self.sandbox_name.clone(),
            filesystem_allow,
            filesystem_read,
            filesystem_deny,
            local_temp: None,
            filesystem_write_deny: Vec::new(),
            filesystem_write_except: Vec::new(),
            // A baseline rule like the others kept here: an installer that
            // probes an optional file under `/etc` gets `ENOENT` too.
            filesystem_metadata: baseline(&self.filesystem_metadata),
            filesystem_mask: Vec::new(),
            filesystem_readonly_protect: Vec::new(),
            not_applied: Vec::new(),
            provisioning_network_allow: Vec::new(),
            network_block: true,
            network_allow_domain,
            network_ports: Vec::new(),
            network_loopback_any: false,
            allocations: Vec::new(),
            network_proxy_port: None,
            unix_socket_bind: Vec::new(),
            credentials_broker: Vec::new(),
            agent_launch_env: Vec::new(),
            mach_lookup_deny: grants
                .keychain
                .services()
                .iter()
                .map(|s| AnnotatedValue::new(*s, ours.clone()))
                .collect(),
            mach_lookup_allow: grants
                .keychain
                .allowed()
                .iter()
                .map(|s| AnnotatedValue::new(*s, ours.clone()))
                .collect(),
            signal_mode: self.signal_mode,
            sandbox_identity: None,
            base_runtime: None,
        }
    }

    pub fn wants_egress_proxy(&self) -> bool {
        self.network_block && !self.network_allow_domain.is_empty()
    }

    /// Whether this sandbox should get its own network namespace, giving
    /// its declared ports a private table instead of the host's shared
    /// one — the fix for two sandboxes both binding 5432 (README's own
    /// "Why").
    ///
    /// **Every `network.default = "deny"` sandbox**, with or without
    /// `network.allow`, and whether or not it declares anything to isolate.
    /// Filtered egress still works from inside the namespace, through the
    /// keeper's relay to the proxy's unix socket (`add-egress-proxy` E7),
    /// and the reason for isolating even a sandbox with no ports is UDP,
    /// explained in the body below.
    ///
    /// **This comment used to describe an earlier, narrower rule** (zero
    /// egress and something to isolate, "false whenever `wants_egress_proxy`
    /// would be true"), and it outlived the change to the code by long
    /// enough to mislead: port allocation's tests were first written on the
    /// assumption that a sandbox with `network.allow` shares the host's
    /// loopback, and found it isolated.
    ///
    /// So a sandbox shares the host's loopback only with
    /// `network.default = "allow"`, or on a host that cannot create the
    /// namespace (`up` warns there). That is where port allocation applies.
    pub fn wants_network_isolation(&self, _services_declared: bool) -> bool {
        // Every deny-network sandbox, not only those with something to
        // isolate. That second condition used to be here and was removed
        // for a security reason, not a tidiness one.
        //
        // **Landlock's network rules are TCP-only.** `NetPort` gates
        // `connect`/`bind` for AF_INET stream sockets and says nothing
        // about UDP, so a sandbox with `network.default = "deny"` — with
        // or without an allowlist — could open a UDP socket and complete
        // a full DNS round-trip to 8.8.8.8, measured. nono does have a
        // seccomp filter that denies UDP, but it is `apply_auto`'s
        // fallback for pre-V4 Landlock kernels and is never installed on
        // a V6 host. Same shape as the `install_seccomp_proxy_filter`
        // finding in `add-egress-proxy` task 0: the library has two
        // paths, and the modern one does not cover what the fallback did.
        //
        // A network namespace closes it without needing either filter —
        // an isolated sandbox has no route out at all, so UDP fails with
        // `ENETUNREACH` regardless of protocol coverage. Egress that
        // *is* wanted still works, because it goes through the relay
        // (`add-egress-proxy` E7), which is TCP to the proxy's own port.
        //
        // The cost of widening this is a namespace for sandboxes that
        // declare no ports — which is a probe and an `unshare`, and
        // nothing observable, since a sandbox with no declared ports has
        // no host-visible ports to lose.
        self.network_block
    }

    /// Whether isolating this sandbox would collide with a port it
    /// declared for itself.
    ///
    /// The relay binds the host proxy's own port number *inside* the
    /// namespace, which is what keeps `HTTP_PROXY` and the compiled
    /// `proxy_only` gate identical isolated or not. A fresh namespace has
    /// every port free, so the only possible clash is this sandbox's own
    /// `network.ports` — and the proxy port is OS-assigned from the
    /// ephemeral range, so a manifest naming 5432 or 3000 never hits it.
    /// Checked rather than assumed, because the consequence would be the
    /// relay silently failing to bind and egress disappearing with it.
    pub fn proxy_port_collides_with_declared_ports(&self, proxy_port: u16) -> bool {
        self.network_ports.iter().any(|p| p.value == proxy_port)
    }

    /// Grant service ports known only once the provider is resolved: for a
    /// `network.services` entry with a `var` and no `port`, in a sandbox
    /// with its own namespace, the value the provider declares for it
    /// (`ports::declared_ports`). Origin `manifest:network.services`, since
    /// the manifest's request is what grants it.
    pub fn with_service_ports(mut self, ports: impl IntoIterator<Item = u16>) -> Self {
        for port in ports {
            if !self.network_ports.iter().any(|p| p.value == port) {
                self.network_ports.push(AnnotatedPort {
                    value: port,
                    origin: Origin::Manifest("network.services"),
                });
            }
        }
        self
    }

    /// Grant the ports allocated for this sandbox (`add-port-allocation`),
    /// as (service, variable, port), with origin `allocated`, and record
    /// each against its request for rendering. Known only once `up` has
    /// chosen or reclaimed them, like the proxy port, so folded in
    /// afterwards rather than being part of [`compile`]. An allocation whose
    /// request is no longer in the manifest is ignored: it grants nothing.
    pub fn with_allocations(
        mut self,
        allocations: impl IntoIterator<Item = (String, String, u16)>,
    ) -> Self {
        for (service, var, port) in allocations {
            let Some(request) = self
                .allocations
                .iter_mut()
                .find(|(s, v, _)| *s == service && *v == var)
            else {
                continue;
            };
            request.2 = Some(port);
            if !self.network_ports.iter().any(|p| p.value == port) {
                self.network_ports.push(AnnotatedPort {
                    value: port,
                    origin: Origin::Allocated,
                });
            }
        }
        self
    }

    /// Fold in the egress proxy's bound port, once `up` has actually
    /// started it (see [`Self::wants_egress_proxy`]). See
    /// `network_proxy_port`'s doc for why this isn't part of [`compile`].
    pub fn with_proxy_port(mut self, port: u16) -> Self {
        self.network_proxy_port = Some(port);
        self
    }

    /// Fold in the brokered credentials `up` routed through the proxy
    /// (`[[credentials.broker]]`): host, header and variables, never the
    /// value. See [`CompiledPolicy::credentials_broker`].
    pub fn with_brokers(mut self, brokers: &[crate::config::BrokerDecl]) -> Self {
        self.credentials_broker.extend(brokers.iter().map(|b| {
            AnnotatedValue::new(
                format!(
                    "{} ({}; ${} via ${})",
                    b.host, b.header, b.env, b.endpoint_env
                ),
                Origin::CredentialBroker,
            )
        }));
        self
    }

    /// Appends brew's hosts to `network_allow_domain` with origin
    /// `brew:network` (`add-brew-package-layer` D8). `up` passes them only
    /// for a sandbox with a prefix whose manifest keeps `[network] brew`.
    pub fn with_brew_hosts(mut self, hosts: &[String]) -> Self {
        for host in hosts {
            let lower = host.to_ascii_lowercase();
            if !self
                .network_allow_domain
                .iter()
                .any(|d| d.value.eq_ignore_ascii_case(&lower) && d.origin == Origin::BrewNetwork)
            {
                self.network_allow_domain
                    .push(AnnotatedValue::new(lower, Origin::BrewNetwork));
            }
        }
        self
    }

    /// Appends active recipe API hosts to `network_allow_domain` with origin
    /// `agent:<recipe>`.
    pub fn with_agent_hosts(mut self, recipe: &'static str, hosts: &[String]) -> Self {
        let origin = Origin::Agent(recipe);
        for host in hosts {
            let lower = host.to_ascii_lowercase();
            if !self
                .network_allow_domain
                .iter()
                .any(|d| d.value.eq_ignore_ascii_case(&lower) && d.origin == origin)
            {
                self.network_allow_domain
                    .push(AnnotatedValue::new(lower, origin.clone()));
            }
        }
        self
    }

    /// Composes all rules for the selected agent package with origin `agent:<recipe>`:
    /// its read-only immutable object (when materialized), the host system data
    /// its recipe names (`requires.<platform>.system_data`, read-only), sandbox
    /// `HOME` read-write grant, active API hosts, and agent-only `[launch.env]` names.
    #[allow(clippy::too_many_arguments)]
    pub fn with_agent(
        mut self,
        recipe: &'static str,
        object_content_dir: Option<&std::path::Path>,
        system_data: &[String],
        sandbox_home: &std::path::Path,
        hosts: &[String],
        launch_env: &std::collections::BTreeMap<String, String>,
    ) -> Self {
        let origin = Origin::Agent(recipe);
        if let Some(dir) = object_content_dir {
            self.filesystem_read.push(AnnotatedValue::new(
                dir.to_string_lossy().into_owned(),
                origin.clone(),
            ));
        }
        for name in system_data {
            // Recipe parsing already refused a name outside the closed list.
            if let Some(path) = crate::agent_package::recipe::system_data_path(name) {
                self.filesystem_read
                    .push(AnnotatedValue::new(path.to_owned(), origin.clone()));
            }
        }
        self.filesystem_allow.push(AnnotatedValue::new(
            sandbox_home.to_string_lossy().into_owned(),
            origin.clone(),
        ));
        self = self.with_agent_hosts(recipe, hosts);
        for key in launch_env.keys() {
            self.agent_launch_env.push(AnnotatedValue::new(
                format!("{key} (agent only)"),
                origin.clone(),
            ));
        }
        self
    }

    /// The recipe's `shell_env` names with the `bash` `up` recorded for them
    /// (`add-agent-bash-shell` D2). Shown, like `[launch.env]`; the path is
    /// inside a grant the environment already has, so this adds none.
    pub fn with_agent_shell(
        mut self,
        recipe: &'static str,
        shell_env: &[String],
        agent_shell: Option<&str>,
    ) -> Self {
        for key in shell_env {
            let value = agent_shell.unwrap_or("resolved at `up`");
            self.agent_launch_env.push(AnnotatedValue::new(
                format!("{key} = {value} (agent only)"),
                Origin::Agent(recipe),
            ));
        }
        self
    }

    /// Record a pathname unix socket this sandbox must be able to bind and
    /// connect itself — see [`CompiledPolicy::unix_socket_bind`] for why
    /// this exists and why only macOS acts on it.
    /// Adds one `filesystem.read` grant post-hoc, for the same reason
    /// [`Self::with_unix_socket_bind`] exists: a path known only at `up` and
    /// therefore absent from the manifest the policy compiled from.
    pub fn with_read(mut self, path: impl Into<String>, origin: Origin) -> Self {
        self.filesystem_read
            .push(AnnotatedValue::new(path.into(), origin));
        self
    }

    pub fn with_unix_socket_bind(mut self, path: impl Into<String>, origin: Origin) -> Self {
        self.unix_socket_bind
            .push(AnnotatedValue::new(path.into(), origin));
        self
    }

    /// A fleet agent's clone root, read-write: see [`Origin::FleetClone`].
    pub fn with_fleet_clone_grant(mut self, root: impl Into<String>) -> Self {
        self.filesystem_allow
            .push(AnnotatedValue::new(root.into(), Origin::FleetClone));
        self
    }

    /// Grant read access to *this build* of the devcroft binary, with
    /// `Origin::Baseline` — the keeper must be able to read+exec itself
    /// inside the boundary it applies to itself, and no baseline group can
    /// know where a given build lives (own-policy-baseline task 6.1).
    /// `to_capability_set` folds this in like any other `filesystem_read`
    /// grant, so it's rendered and explainable like every other rule.
    ///
    /// **The file, not its directory.** It was the directory until
    /// 2026-11-03, which made everything installed beside devcroft — all of
    /// `~/.cargo/bin` after a `cargo install` — readable and executable in
    /// every sandbox: host binaries, the access `own-policy-baseline`
    /// removed, back by a side door (measured: a sibling binary ran).
    pub fn with_keeper_exe_grant(mut self, exe: impl Into<String>) -> Self {
        self.filesystem_read
            .push(AnnotatedValue::new(exe.into(), Origin::Baseline));
        self
    }
}

#[cfg(test)]
mod tests {

    /// A recipe's `system_data` becomes a read-only grant with the agent's
    /// origin, and nothing else: `why` finds it readable, never writable.
    #[test]
    fn agent_system_data_is_read_only_with_the_agent_origin() {
        let (manifest, _) = crate::config::parse("[sandbox]\nname = \"n\"\n").unwrap();
        let home = std::path::Path::new("/p/.devcroft/n/home");
        let compiled = compile(&manifest).with_agent(
            "opencode",
            None,
            &["icu".to_owned()],
            home,
            &[],
            &Default::default(),
        );
        let icu: Vec<_> = compiled
            .filesystem_read
            .iter()
            .filter(|r| r.value == "/usr/share/icu")
            .collect();
        assert_eq!(icu.len(), 1);
        assert_eq!(icu[0].origin.to_string(), "agent:opencode");
        let check = |op| {
            why_resolved(
                &compiled,
                std::path::Path::new("/usr/share/icu/icudt76l.dat"),
                std::path::Path::new("/p"),
                None,
                op,
            )
            .allowed
        };
        assert!(check(Op::Read));
        assert!(!check(Op::Write));
        let without =
            compile(&manifest).with_agent("opencode", None, &[], home, &[], &Default::default());
        assert!(
            !without
                .filesystem_read
                .iter()
                .any(|r| r.value == "/usr/share/icu")
        );
    }

    /// Provisioning keeps the runtime filesystem and takes nothing of its
    /// network: not its allowlist, not its ports.
    #[test]
    fn the_artifact_directory_is_read_only_but_for_what_the_sandbox_writes() {
        let (manifest, _) =
            crate::config::parse("[sandbox]\nname = \"n\"\n[env]\nprovider = \"nix\"\n").unwrap();
        for (name, cache_writable) in [("n", false), ("swift", true)] {
            let dir = std::path::Path::new("/p/.devcroft").join(name);
            let compiled = compile(&manifest).with_runtime_dirs(&dir, 1, true);
            let writable = |path: &str| {
                why_resolved(
                    &compiled,
                    &dir.join(path),
                    std::path::Path::new("/p"),
                    None,
                    Op::Write,
                )
                .allowed
            };
            assert!(writable("home/x") && writable("run/svc.sock"));
            assert!(!writable("policy.json") && !writable("ns/ls") && !writable("new"));
            assert_eq!(writable("cache/x"), cache_writable);
        }
    }

    #[test]
    fn the_provisioning_policy_replaces_the_network_and_keeps_the_filesystem() {
        let (manifest, _) = crate::config::parse(
            "[sandbox]\nname = \"pv\"\n\n\
             [network]\ndefault = \"allow\"\nports = [8080]\n",
        )
        .unwrap();
        let runtime = compile(&manifest).with_provider_grants("nix", &["/nix/store".to_owned()]);
        let none = runtime.for_provisioning(&[]);
        assert!(none.network_block && none.network_allow_domain.is_empty());
        assert!(none.network_ports.is_empty() && !none.wants_egress_proxy());
        assert_eq!(none.filesystem_read, runtime.filesystem_read);
        let some = runtime.for_provisioning(&["registry.npmjs.org".to_owned()]);
        assert!(some.wants_egress_proxy());
        assert_eq!(
            some.network_allow_domain[0].origin,
            Origin::Manifest("provisioning.network.allow")
        );
    }

    /// The artifact `up` writes for its own sandbox must read back as the
    /// same policy, origins included, or `why` inside the sandbox answers
    /// with something other than what the backend was given.
    #[test]
    fn a_compiled_policy_round_trips_through_its_artifact_with_origins() {
        let (manifest, _) = crate::config::parse(
            "[sandbox]\nname = \"rt\"\n\n[env]\nprovider = \"nix\"\n\n\
             [network]\nallow = [\"crates.io\"]\nports = [8080]\n",
        )
        .unwrap();
        let compiled = compile(&manifest)
            .with_provider_grants("nix", &["/nix/store".to_owned()])
            .with_proxy_port(4242)
            .with_unix_socket_bind("/p/.devcroft/rt/services.sock".to_owned(), Origin::Baseline);
        let json = serde_json::to_string(&compiled).unwrap();
        assert!(json.contains("\"provider:nix\""), "{json}");
        let back: CompiledPolicy = serde_json::from_str(&json).unwrap();
        assert_eq!(back, compiled);
    }

    use super::*;
    use crate::config::parse;

    /// `fix-macos-agent-baseline` D2 and D3: on macOS the `/etc` link is a
    /// baseline metadata rule, never a read grant, and the baseline's read
    /// list is the one it had, without the ICU data (D1, withdrawn); Linux
    /// gets no metadata rule, and its read list is the one it had.
    #[test]
    fn the_macos_baseline_resolves_etc_and_the_read_lists_are_unchanged() {
        let (manifest, _) = parse("[sandbox]\nname = \"b\"\n").unwrap();
        let compiled = compile(&manifest);
        let baseline_reads: Vec<&str> = compiled
            .filesystem_read
            .iter()
            .filter(|a| a.origin == Origin::Baseline)
            .map(|a| a.value.as_str())
            .collect();
        let is_etc = |a: &AnnotatedValue| a.value == "/etc" || a.value == "/private/etc";
        assert!(
            !compiled
                .filesystem_allow
                .iter()
                .chain(&compiled.filesystem_read)
                .any(is_etc),
            "/etc is never a grant"
        );
        if cfg!(target_os = "macos") {
            assert_eq!(
                compiled.filesystem_metadata,
                [AnnotatedValue::new("/etc", Origin::Baseline)]
            );
            assert_eq!(
                baseline_reads,
                [
                    "/usr/lib",
                    "/System/Library",
                    "/private/var/db/dyld",
                    "/var/db/dyld",
                    "/dev/urandom",
                ]
            );
        } else {
            assert!(compiled.filesystem_metadata.is_empty());
            assert_eq!(
                baseline_reads,
                [
                    "/lib",
                    "/lib64",
                    "/lib/x86_64-linux-gnu",
                    "/lib/aarch64-linux-gnu",
                    "/usr/lib",
                    "/usr/lib64",
                    "/usr/lib/x86_64-linux-gnu",
                    "/usr/lib/aarch64-linux-gnu",
                    "/etc/ld.so.cache",
                    "/dev/urandom",
                ]
            );
        }
    }

    #[test]
    fn minimal_manifest_grants_workspace_and_denies_all_credentials() {
        let (manifest, _) = parse("[sandbox]\nname = \"myproj\"\n").unwrap();
        let compiled = compile(&manifest);

        assert!(
            compiled
                .filesystem_allow
                .contains(&AnnotatedValue::new(".", Origin::Workspace))
        );
        assert!(
            !compiled
                .filesystem_allow
                .iter()
                .chain(&compiled.filesystem_read)
                .chain(&compiled.filesystem_deny)
                .any(|a| matches!(a.origin, Origin::Manifest(k) if k.starts_with("filesystem")))
        );
        assert!(
            compiled
                .filesystem_deny
                .contains(&AnnotatedValue::new(DEVCROFT_DATA_DIR, Origin::Baseline))
        );
        for sensitive in SENSITIVE_PATHS {
            assert!(
                compiled
                    .filesystem_deny
                    .contains(&AnnotatedValue::new(*sensitive, Origin::Baseline)),
                "expected baseline deny for {sensitive}"
            );
        }
    }

    /// `remove-manifest-filesystem` Task 3.5: an artifact recorded by the
    /// previous release with `manifest:filesystem.*` origins deserializes
    /// and still renders and explains through `render` and `why`.
    #[test]
    fn legacy_policy_artifact_with_manifest_filesystem_origins_deserializes() {
        let mut legacy = compile(&parse("[sandbox]\nname = \"old\"\n").unwrap().0);
        legacy.filesystem_allow = vec![
            AnnotatedValue::new(".", Origin::Manifest("filesystem.allow")),
            AnnotatedValue::new("~/.ssh", Origin::Manifest("filesystem.allow")),
        ];
        legacy.filesystem_read.push(AnnotatedValue::new(
            "/opt/shared",
            Origin::Manifest("filesystem.read"),
        ));
        legacy.filesystem_deny.retain(|d| d.value != "~/.ssh");
        legacy.filesystem_deny.push(AnnotatedValue::new(
            "secrets",
            Origin::Manifest("filesystem.deny"),
        ));

        let json = serde_json::to_string(&legacy).unwrap();
        let back: CompiledPolicy = serde_json::from_str(&json).unwrap();
        let rendered = render::render(&back);
        assert!(rendered.contains("manifest:filesystem.allow"), "{rendered}");
        assert!(rendered.contains("manifest:filesystem.read"), "{rendered}");
        assert!(rendered.contains("manifest:filesystem.deny"), "{rendered}");

        let ssh = why_path(&back, "~/.ssh/id_rsa", Op::Read);
        assert!(ssh.allowed);
        assert_eq!(ssh.origin, Some(Origin::Manifest("filesystem.allow")));
    }

    /// `remove-manifest-filesystem` Task 3.8: `[ssh] forward_agent = true`
    /// adds only the `SSH_AUTH_SOCK` path with origin `manifest:ssh.forward_agent`,
    /// and without the key no filesystem rule has a `manifest:` origin.
    #[test]
    fn ssh_forward_agent_adds_only_socket_with_manifest_origin() {
        let (without_m, _) = parse("[sandbox]\nname = \"s\"\n").unwrap();
        let without = compile(&without_m);
        assert!(
            !without
                .filesystem_allow
                .iter()
                .chain(&without.filesystem_read)
                .any(|r| matches!(r.origin, Origin::Manifest(_)))
        );

        let (with_m, _) = parse("[sandbox]\nname = \"s\"\n[ssh]\nforward_agent = true\n").unwrap();
        let with = compile(&with_m)
            .with_unix_socket_bind("/tmp/agent.sock", Origin::Manifest("ssh.forward_agent"))
            .with_read("/tmp/agent.sock", Origin::Manifest("ssh.forward_agent"));
        let manifest_fs: Vec<_> = with
            .filesystem_read
            .iter()
            .filter(|r| matches!(r.origin, Origin::Manifest(_)))
            .collect();
        assert_eq!(manifest_fs.len(), 1);
        assert_eq!(manifest_fs[0].value, "/tmp/agent.sock");
        assert_eq!(manifest_fs[0].origin, Origin::Manifest("ssh.forward_agent"));
        assert!(
            !with
                .filesystem_allow
                .iter()
                .any(|r| matches!(r.origin, Origin::Manifest(_)))
        );
    }

    #[test]
    fn manifest_rules_carry_manifest_origin() {
        let (manifest, _) = parse(
            r#"
            [sandbox]
            name = "myproj"
            [network]
            default = "allow"
            allow = ["github.com"]
            "#,
        )
        .unwrap();
        let compiled = compile(&manifest);

        assert!(
            compiled
                .filesystem_allow
                .contains(&AnnotatedValue::new(".", Origin::Workspace))
        );
        assert!(compiled.network_allow_domain.contains(&AnnotatedValue::new(
            "github.com",
            Origin::Manifest("network.allow")
        )));
        assert!(!compiled.network_block);
    }

    #[test]
    fn compilation_is_deterministic() {
        let (manifest, _) = parse(
            r#"
            [sandbox]
            name = "myproj"
            [network]
            allow = ["github.com"]
            "#,
        )
        .unwrap();

        let a = compile(&manifest).to_capability_plan();
        let b = compile(&manifest).to_capability_plan();
        assert_eq!(a, b);
    }

    #[test]
    fn with_provider_grants_tags_grants_with_provider_origin() {
        let (manifest, _) = parse("[sandbox]\nname = \"myproj\"\n").unwrap();
        let compiled = compile(&manifest).with_provider_grants("nix", &["/nix/store".to_string()]);

        assert!(
            compiled
                .filesystem_read
                .contains(&AnnotatedValue::new("/nix/store", Origin::Provider("nix")))
        );
    }

    /// Spec: "Provider does not weaken the sandbox" — a provider's grants
    /// can only ever land in `filesystem_read`, never `filesystem_allow`
    /// (write). `Resolution` (provider/mod.rs) has no field through which
    /// a provider implementation could even express a write grant, and
    /// `with_provider_grants` only ever appends to `filesystem_read` — this
    /// pins that structural guarantee down as a test, for both providers
    /// sharing the same merge path (flox and nix alike).
    #[test]
    fn with_provider_grants_never_touches_filesystem_allow() {
        let (manifest, _) = parse("[sandbox]\nname = \"myproj\"\n").unwrap();
        let before = compile(&manifest);
        let after = before.clone().with_provider_grants(
            "nix",
            &["/nix/store".to_string(), "/some/other".to_string()],
        );

        assert_eq!(before.filesystem_allow, after.filesystem_allow);
    }

    #[test]
    fn with_provider_grants_keeps_workspace_grant_untouched() {
        let (manifest, _) = parse(
            r#"
            [sandbox]
            name = "myproj"
            "#,
        )
        .unwrap();
        let compiled = compile(&manifest).with_provider_grants("flox", &["/nix/store".to_string()]);

        assert!(
            compiled
                .filesystem_allow
                .contains(&AnnotatedValue::new(".", Origin::Workspace))
        );
        assert!(
            compiled
                .filesystem_read
                .contains(&AnnotatedValue::new("/nix/store", Origin::Provider("flox")))
        );
    }

    /// The JSON-profile-shape test this replaced (`nono_profile_json_matches_expected_shape`)
    /// and the real-nono functional test (`compiled_profile_validates_and_executes_under_real_nono`)
    /// are both gone, not replaced in kind: `capability_set.rs`'s own tests
    /// cover the shape (a `CapabilitySet` actually contains the right
    /// grants), and a unit test cannot call `Sandbox::apply_auto` at all —
    /// it's irreversible and process-wide, so applying it inside a `cargo
    /// test` process would restrict every other test sharing that process.
    /// The real functional proof ("self-restriction actually works") lives
    /// in the integration suite (`tests/*.rs`), which spawns the real
    /// binary as its own process — see `use-nono-library` task group 4.
    /// `add-port-allocation` 3.4 and 1.3: an allocated and a fixed port
    /// render distinguishably; the same recorded allocation compiles the
    /// same way every time; with nothing recorded the request is pending
    /// and grants nothing; and without a request nothing changes at all.
    #[test]
    fn allocations_render_distinguishably_and_never_invent_a_port() {
        let text = "[sandbox]\nname = \"p\"\n[network]\nports = [5432]\n\
                    [network.services.api]\nvar = \"API_PORT\"\n";
        let (manifest, _) = parse(text).unwrap();
        let recorded = || [("api".to_string(), "API_PORT".to_string(), 23456u16)];

        let with = compile(&manifest).with_allocations(recorded());
        let rendered = render::render(&with);
        assert!(rendered.contains("5432") && rendered.contains("manifest:network.ports"));
        assert!(
            rendered.contains("23456") && rendered.contains("allocated"),
            "{rendered}"
        );
        assert!(rendered.contains("api.API_PORT"), "{rendered}");
        assert_eq!(
            rendered,
            render::render(&compile(&manifest).with_allocations(recorded())),
            "the same recorded allocation renders byte-identically"
        );

        let pending = compile(&manifest);
        assert!(
            pending
                .network_ports
                .iter()
                .all(|p| p.origin != Origin::Allocated)
        );
        let rendered = render::render(&pending);
        assert!(
            rendered.contains("api.API_PORT") && rendered.contains("pending"),
            "{rendered}"
        );

        // No request: no section, no rule, and a stale record grants nothing.
        let (plain, _) = parse("[sandbox]\nname = \"p\"\n[network]\nports = [5432]\n").unwrap();
        let plain = compile(&plain).with_allocations(recorded());
        assert!(!render::render(&plain).contains("network.allocations"));
        assert_eq!(plain.network_ports.len(), 1);
    }

    /// A service's declared port is a bind grant with its own origin, and
    /// never a second rule for a port `network.ports` already lists.
    #[test]
    fn a_declared_service_port_is_granted_once_with_its_own_origin() {
        let (manifest, _) = parse(
            "[sandbox]\nname = \"myproj\"\n[network]\nports = [5432]\n\
             [network.services.db]\nport = 5432\n[network.services.api]\nport = 8710\n",
        )
        .unwrap();
        let compiled = compile(&manifest);
        let ports: Vec<(u16, Origin)> = compiled
            .network_ports
            .iter()
            .map(|p| (p.value, p.origin.clone()))
            .collect();
        assert_eq!(
            ports,
            [
                (5432, Origin::Manifest("network.ports")),
                (8710, Origin::Manifest("network.services")),
            ]
        );
        // Without the table, compilation is exactly what it was.
        let (plain, _) =
            parse("[sandbox]\nname = \"myproj\"\n[network]\nports = [5432]\n").unwrap();
        assert_eq!(compile(&plain).network_ports.len(), 1);
    }

    #[test]
    fn network_ports_compile_to_open_port_alongside_a_deny_default() {
        let (manifest, _) =
            parse("[sandbox]\nname = \"myproj\"\n[network]\ndefault = \"deny\"\nports = [5432]\n")
                .unwrap();
        let compiled = compile(&manifest);

        assert!(compiled.network_block, "egress stays denied");
        assert_eq!(compiled.network_ports.len(), 1);
        assert_eq!(compiled.network_ports[0].value, 5432);
        assert_eq!(
            compiled.network_ports[0].origin,
            Origin::Manifest("network.ports")
        );

        let plan = compiled.to_capability_plan();
        assert!(plan.network_block);
        assert_eq!(plan.network_ports, vec![5432]);
    }

    #[test]
    fn every_deny_network_sandbox_is_isolated_regardless_of_ports_or_egress() {
        let deny_with_ports = compile(
            &parse("[sandbox]\nname = \"p\"\n[network]\ndefault = \"deny\"\nports = [5432]\n")
                .unwrap()
                .0,
        );
        assert!(deny_with_ports.wants_network_isolation(false));
        assert!(deny_with_ports.wants_network_isolation(true));

        // A bare deny sandbox is isolated too, and this assertion was
        // inverted to make it so. It used to read "nothing to isolate:
        // entering a namespace would cost a syscall for no observable
        // benefit" — which was true about *ports* and wrong about
        // egress. Landlock's network rules are TCP-only, so such a
        // sandbox could send UDP freely; the namespace is what denies
        // it (`tests/udp_egress_denied.rs`).
        let deny_bare = compile(
            &parse("[sandbox]\nname = \"p\"\n[network]\ndefault = \"deny\"\n")
                .unwrap()
                .0,
        );
        assert!(deny_bare.wants_network_isolation(false));
        assert!(deny_bare.wants_network_isolation(true));

        // **An allowlist no longer disqualifies isolation.** This
        // assertion was inverted when written this morning, on the
        // reasoning that an isolated namespace could not reach the
        // host-bound proxy. It can: the proxy listens on a unix socket,
        // which crosses a network namespace, and the keeper relays to it
        // from inside (add-egress-proxy design.md E7). Both properties
        // now hold together, which is the combination an agent needs —
        // asserted end to end in `tests/isolated_egress_e2e.rs`.
        let deny_with_allow = compile(
            &parse(
                "[sandbox]\nname = \"p\"\n\
                 [network]\ndefault = \"deny\"\nallow = [\"example.com\"]\nports = [5432]\n",
            )
            .unwrap()
            .0,
        );
        assert!(deny_with_allow.wants_network_isolation(true));
        assert!(deny_with_allow.wants_egress_proxy());
    }

    #[test]
    fn an_unfiltered_network_default_still_gets_no_isolation() {
        // `default = "allow"` means "reach the real network directly",
        // and there is no proxy in that case to relay through — so an
        // isolated namespace would have no route out at all. This is the
        // one case the relay does not rescue, and it stays excluded by
        // `network_block` being false.
        let allow_default = compile(
            &parse("[sandbox]\nname = \"p\"\n[network]\ndefault = \"allow\"\nports = [5432]\n")
                .unwrap()
                .0,
        );
        assert!(!allow_default.wants_network_isolation(true));
        assert!(!allow_default.wants_egress_proxy());
    }

    #[test]
    fn the_proxy_port_collision_guard_only_fires_on_a_declared_port() {
        let compiled = compile(
            &parse(
                "[sandbox]\nname = \"p\"\n\
                 [network]\ndefault = \"deny\"\nallow = [\"example.com\"]\nports = [5432]\n",
            )
            .unwrap()
            .0,
        );
        // The relay binds the proxy's own number inside the namespace, so
        // this is the one collision a fresh namespace does not rule out.
        assert!(compiled.proxy_port_collides_with_declared_ports(5432));
        assert!(!compiled.proxy_port_collides_with_declared_ports(41234));
    }

    fn materialization_grants(keychain: KeychainDenial) -> MaterializationGrants {
        MaterializationGrants {
            provider: "pixi",
            staging: "/store/pixi/obj".into(),
            temp: "/store/pixi/obj.tmp".into(),
            inputs: vec!["/store/pixi/obj.inputs".into()],
            installer: "/opt/bin/pixi".into(),
            runtime: Some((3, "/rt/gen-3".into())),
            host_libraries: vec!["/usr/lib/libSystem.B.dylib".into()],
            host_files: Vec::new(),
            trust_store: Vec::new(),
            project_read: None,
            lock_hosts: vec!["conda.anaconda.org".into(), "files.pythonhosted.org".into()],
            backend_hosts: vec![
                ("pypi", "pypi.org".into()),
                ("pypi", "files.pythonhosted.org".into()),
            ],
            broker_hosts: vec!["private.example".into()],
            keychain,
        }
    }

    /// `add-confined-materialization` C2: the installer gets the baseline and
    /// what installing needs, and nothing the manifest granted the sandbox.
    #[test]
    fn materialization_keeps_the_baseline_and_drops_every_sandbox_grant() {
        let (manifest, _) = crate::config::parse(
            "[sandbox]\nname = \"m\"\n[env]\nprovider = \"pixi\"\n\
             [network]\ndefault = \"deny\"\nallow = [\"api.example.com\"]\nports = [5432]\n",
        )
        .unwrap();
        let runtime = compile(&manifest).with_provider_grants("pixi", &["/store/obj".to_owned()]);
        let m = runtime.for_materialization(&materialization_grants(KeychainDenial::All));

        let all = || {
            m.filesystem_allow
                .iter()
                .chain(&m.filesystem_read)
                .chain(&m.network_allow_domain)
        };
        assert!(
            !all().any(|a| matches!(a.origin, Origin::Manifest(_) | Origin::Workspace)),
            "a sandbox grant reached materialization: {m:#?}"
        );
        assert!(!m.filesystem_allow.iter().any(|a| a.value == "."));
        assert!(!m.filesystem_read.iter().any(|a| a.value == "/store/obj"));

        let writable: Vec<&str> = m
            .filesystem_allow
            .iter()
            .filter(|a| a.origin != Origin::Baseline)
            .map(|a| a.value.as_str())
            .collect();
        assert_eq!(writable, ["/store/pixi/obj", "/store/pixi/obj.tmp"]);
        // Baseline denials still win.
        assert!(
            m.filesystem_deny
                .iter()
                .any(|d| d.value == "~/.ssh" && d.origin == Origin::Baseline)
        );
        assert!(m.network_block);
        assert!(m.network_ports.is_empty() && m.allocations.is_empty());
        assert!(m.filesystem_write_deny.is_empty());
        assert!(
            m.filesystem_read
                .iter()
                .any(|a| a.value == "/opt/bin/pixi" && a.origin == Origin::Provider("pixi"))
        );
        assert!(
            m.filesystem_read
                .iter()
                .any(|a| a.value == "/rt/gen-3" && a.origin == Origin::Runtime(3))
        );
    }

    #[test]
    fn materialization_always_denies_sensitive_paths() {
        let (manifest, _) = crate::config::parse("[sandbox]\nname = \"m\"\n").unwrap();
        let runtime = compile(&manifest);
        let m = runtime.for_materialization(&materialization_grants(KeychainDenial::All));
        for sensitive in SENSITIVE_PATHS {
            assert!(
                m.filesystem_deny
                    .iter()
                    .any(|d| d.value == *sensitive && d.origin == Origin::Baseline),
                "{sensitive} is not denied: {:#?}",
                m.filesystem_deny
            );
        }
    }

    #[test]
    fn materialization_hosts_carry_where_they_came_from_once_each() {
        let runtime = compile(&crate::config::parse("[sandbox]\nname = \"m\"\n").unwrap().0);
        let m = runtime.for_materialization(&materialization_grants(KeychainDenial::All));
        let hosts: Vec<(String, String)> = m
            .network_allow_domain
            .iter()
            .map(|a| (a.value.clone(), a.origin.to_string()))
            .collect();
        assert_eq!(
            hosts,
            [
                ("conda.anaconda.org".into(), "materialization:pixi".into()),
                (
                    "files.pythonhosted.org".into(),
                    "materialization:pixi".into()
                ),
                ("pypi.org".into(), "materialization:pixi:pypi".into()),
                ("private.example".into(), "credential:broker".into()),
            ]
        );
        assert!(m.wants_egress_proxy());
    }

    #[test]
    fn materialization_reads_the_project_only_when_asked() {
        let runtime = compile(&crate::config::parse("[sandbox]\nname = \"m\"\n").unwrap().0);
        let mut grants = materialization_grants(KeychainDenial::All);
        let without = runtime.for_materialization(&grants);
        assert!(!without.filesystem_read.iter().any(|a| a.value == "/work/p"));
        grants.project_read = Some("/work/p".into());
        let with = runtime.for_materialization(&grants);
        assert!(with.filesystem_read.iter().any(|a| a.value == "/work/p"));
        assert!(!with.filesystem_allow.iter().any(|a| a.value == "/work/p"));
    }

    /// C2, measured: pixi gets every keychain service denied, mise only the
    /// two its TLS does not need. Carried into the plan the backend gets,
    /// and absent from every other plan's serialization.
    #[test]
    fn keychain_denial_reaches_the_plan_and_only_materialization_has_one() {
        let runtime = compile(&crate::config::parse("[sandbox]\nname = \"m\"\n").unwrap().0);
        let pixi = runtime
            .for_materialization(&materialization_grants(KeychainDenial::All))
            .to_capability_plan();
        assert!(
            pixi.mach_lookup_deny
                .contains(&"com.apple.SecurityServer".to_owned())
        );
        let mise = runtime
            .for_materialization(&materialization_grants(KeychainDenial::DataProtectionOnly))
            .to_capability_plan();
        assert_eq!(
            mise.mach_lookup_deny,
            ["com.apple.secd", "com.apple.security.agent"]
        );
        assert!(
            !mise
                .mach_lookup_deny
                .contains(&"com.apple.trustd".to_owned())
        );

        let plain = serde_json::to_string(&runtime.to_capability_plan()).unwrap();
        assert!(!plain.contains("mach_lookup_deny"), "{plain}");
    }

    #[test]
    fn materialization_origins_round_trip() {
        for origin in [
            Origin::Materialization {
                provider: "mise",
                backend: None,
            },
            Origin::Materialization {
                provider: "mise",
                backend: Some("go"),
            },
        ] {
            let text = serde_json::to_string(&origin).unwrap();
            let back: Origin = serde_json::from_str(&text).unwrap();
            assert_eq!(back, origin, "{text}");
        }
        assert!(serde_json::from_str::<Origin>("\"materialization:\"").is_err());
    }
}
