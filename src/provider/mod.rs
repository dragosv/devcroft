//! The `env-provider` capability: resolves the declarative environment
//! (toolchain, PATH, env vars) a manifest names, host-side, before any
//! sandbox restriction applies (design.md decision 2). Implemented
//! Implemented providers: flox, nix flakes, devbox and devenv. This
//! module also validates `env.provider` against every other name devcroft
//! is ever going to support, rejecting the rest up front with a message
//! naming why, and dispatches the validated name to the right
//! implementation — the one place both `resolve` and staleness
//! fingerprinting are keyed off the provider name, so adding a third
//! provider touches this file once rather than every call site.

pub(crate) mod artifacts;
pub(crate) mod capture;
mod devbox;
mod devenv;
pub(crate) mod flox;
pub(crate) mod mise;
mod nix;
mod pixi;
/// The native macOS Swift provider: outside the standard build
/// (`exclude-swift-from-standard-build`), kept for research only.
#[cfg(feature = "research-swift-provider")]
pub mod swift;
mod validate;

pub use artifacts::{materialization_record, runtime_object_dir};
pub use devbox::DevboxProvider;
pub use devenv::DevenvProvider;
pub use flox::FloxProvider;
pub use mise::{Pin, diagnose as diagnose_mise, pins as mise_pins};
pub use nix::NixProvider;
pub use pixi::{diagnose as diagnose_pixi, pins as pixi_pins};
#[cfg(feature = "research-swift-provider")]
pub use swift::SwiftProvider;
pub use validate::{normalize_provider_name, validate_provider};

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;

/// The multi-user Nix daemon's socket, which flox, nix and devbox all build
/// through. Reaching it is authority over the store every sandbox and every
/// fleet agent on the host shares (`sandbox-provisioning` P2a), which is
/// why fleet refuses to let an agent reach it.
pub const NIX_DAEMON_SOCKET: &str = "/nix/var/nix/daemon-socket/socket";

/// Whether this host can materialize a Nix closure at all — the shared
/// precondition behind every provider test that resolves a *real*
/// environment, since flox, nix and devbox are all frontends over the same
/// store.
///
/// It exists because guarding on `flox --version` or `resolve_on_path("nix")`
/// does not guard on anything the test needs. Both succeed on a host whose
/// `nix-daemon` is not running, where `flox init` still works and
/// `flox activate` then fails on `Connection refused` — so the suite
/// reported a host problem as a devcroft failure. `ensure_nix_usable`'s doc
/// comment had already named the rule ("probes the capability rather than
/// the binary's presence"); the tests were not following it.
///
/// A missing socket returns `true` on purpose. A single-user store has no
/// daemon and builds fine, so absence is not evidence of an unusable host —
/// and the safe direction for a skip guard is to let the test run and fail
/// loudly, never to skip on a condition that does not mean what it says.
///
/// Public for the same reason `policy::backend_supported` is: the
/// integration suite in `tests/` links this crate from outside and needs
/// the same guard. Like everything else here it is internal API — see the
/// crate docs.
pub fn host_can_build_nix_closures() -> bool {
    let socket = Path::new(NIX_DAEMON_SOCKET);
    !socket.exists() || std::os::unix::net::UnixStream::connect(socket).is_ok()
}

/// Resolves a declarative environment host-side, before any sandbox
/// restriction is applied. Implementations run once at `up`; sessions
/// inherit the captured result for free (design.md decision 2).
pub trait Provider {
    /// Capture the activation env diff and the read-only store paths that
    /// must be granted for the resolved toolchain to work.
    fn resolve(&self, project_root: &Path) -> Result<Resolution, ProviderError>;
}

/// Directory-name prefix for a derived, hook-free provider environment
/// (`sandbox-provisioning` P2d, `flox::derive_hook_free_env`).
///
/// Shared here rather than private to the flox provider because two
/// unrelated places must agree on it: the provider creates these
/// directories, and `rm` has to recognise them as a shared cache it may
/// only remove when nothing else is left. A literal repeated in both
/// would be a rename away from leaking directories forever.
pub const DERIVED_ENV_PREFIX: &str = "flox-env-";

/// What a provider's activation produced: the environment diff to inject
/// into the keeper, the read-only paths the compiled policy must grant for
/// the resolved toolchain to run, and any baseline variable activation
/// explicitly removed rather than changed.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Resolution {
    pub env: BTreeMap<String, String>,
    /// Baseline keys activation's output no longer has at all — distinct
    /// from `env`, whose map type can only represent "set to this value",
    /// never "unset". The keeper's process otherwise inherits `up`'s own
    /// ambient environment (see `lifecycle::up::spawn_keeper`), so without
    /// this, a variable activation removes would still leak through from
    /// whoever's shell happened to run `up` — the exact non-reproducibility
    /// `canonical_base_env` was already introduced to close for changed
    /// keys (found during review, previously undetected for removed ones).
    pub unset: Vec<String>,
    /// Store paths this provider's resolved toolchain needs read access
    /// to, compiled into the policy with a `provider:<name>` origin
    /// (`CompiledPolicy::with_provider_grants`) and shown by
    /// `policy --render` under that name.
    ///
    /// **The baseline grants no host library paths** (own-policy-baseline:
    /// `KEEPER_SYSTEM_READ` covers only what the keeper itself needs,
    /// never anything for project code). A closure-tier provider (flox,
    /// nix, devbox) needs nothing here beyond its own store root — the
    /// closure supplies its own linker and C library. A provider whose
    /// runtime links against *host* libraries (mise, pixi, hermit —
    /// `docs/decisions.md` §1's artifact tier) must declare those host
    /// paths here explicitly, or its resolved environment will fail to
    /// execute rather than silently working by inheriting access the
    /// baseline used to grant implicitly. This is the artifact tier's
    /// defining trade-off made visible in the compiled policy rather than
    /// resting on a tier name in documentation.
    pub read_only_grants: Vec<String>,
    /// A provider's own activation script, captured as **data** during
    /// resolution and never executed host-side
    /// (`sandbox-provisioning` P2d).
    ///
    /// `Some` only where a provider both has such a script and can be
    /// materialized without running it — today that means flox's
    /// `[hook].on-activate`, reached through a derived hook-free copy of
    /// the environment. nix and devbox have documented hook-free paths
    /// and never populate this; their project scripts simply do not run.
    ///
    /// The caller runs it *inside* the sandbox, after restriction, which
    /// is what makes provider activation obey the same two-phase rule as
    /// devcroft's own hooks rather than being the one thing that escapes
    /// it.
    pub activation_script: Option<String>,
    /// What this provider has to say about long-lived services. Captured
    /// host-side with the rest of resolution — the declarations are read
    /// from the provider's own manifest, never by running project code.
    pub services: ServiceSupport,
    /// Whether capturing this environment executed an activation hook
    /// the project defines — arbitrary shell, run host-side, before any
    /// restriction, with the invoking user's own network and filesystem
    /// access (`fix-provisioning-hooks`).
    ///
    /// The two-phase rule's justification for trusting the provisioning
    /// phase is that it runs "pinned tooling from a lockfile, not
    /// project code". An `on-activate` block is project code, so when
    /// this is true that justification does not hold and `up` says so.
    ///
    /// It is a fact about *this resolution*, not about the provider:
    /// the same provider reports `false` for a project that defines no
    /// hook, which is what keeps the warning worth reading. Providers
    /// that can capture without executing hooks (nix, via
    /// `print-dev-env --json`) always report `false`.
    pub ran_activation_hook: bool,
}

/// A provider's service story. Deliberately three-valued rather than a
/// bare `Vec`: "this provider has no service concept" and "this provider
/// supports services and none are declared" are different facts, and
/// collapsing them into an empty list is what would let a manifest
/// asking for services under `nix` silently start nothing.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ServiceSupport {
    /// The provider has no service mechanism at all (nix flakes today).
    #[default]
    Unsupported,
    /// The provider supports services; zero or more are declared.
    Declared(Vec<ServiceDecl>),
}

impl ServiceSupport {
    /// The declared services, or an empty slice when unsupported —
    /// for callers that only need to iterate. Callers that must
    /// *distinguish* unsupported from empty (the `up` precondition
    /// check) match on the enum instead.
    pub fn declared(&self) -> &[ServiceDecl] {
        match self {
            ServiceSupport::Unsupported => &[],
            ServiceSupport::Declared(v) => v,
        }
    }
}

/// What a provider's service reader was handed and did not consume.
///
/// Captured with `#[serde(flatten)]` beside the fields a reader names, so
/// a key nobody wrote code for lands here rather than being dropped by
/// serde without anyone noticing — the silence
/// `fix-lossy-service-translation` exists to remove. A reader that names
/// every field it knows still loses the next one its provider adds; this
/// is what makes that loud.
pub(crate) type Unconsumed = BTreeMap<String, serde_json::Value>;

/// The first key in `rest` that *declares something*, dotted under
/// `prefix` (`"ready.http"` → `"ready.http.foo"`); `None` when nothing
/// unconsumed says anything.
///
/// **Null, `false` and empty values are not declarations**, and the line
/// is drawn there on purpose. devenv's `processes` come from a Nix
/// submodule, which emits every option with its default, so a new devenv
/// option reaches devcroft in every project whether or not the project set
/// it. Refusing those would refuse every devenv project on the day devenv
/// added an option. An unknown option whose *default* says something (a
/// non-empty string, `true`, a number) does still fail every project — by
/// name, at layer `provider` — which is the trade chosen over the
/// alternative: that a declaration someone did write is dropped.
pub(crate) fn first_declared_unconsumed(prefix: &str, rest: &Unconsumed) -> Option<String> {
    rest.iter()
        .find(|(_, v)| declares_something(v))
        .map(|(k, _)| match prefix {
            "" => k.clone(),
            p => format!("{p}.{k}"),
        })
}

fn declares_something(value: &serde_json::Value) -> bool {
    use serde_json::Value;
    match value {
        Value::Null | Value::Bool(false) => false,
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => o.values().any(declares_something),
        Value::Bool(true) | Value::Number(_) => true,
    }
}

/// One service the provider's manifest declares. `command` is project
/// code and is only ever executed inside the sandbox, after restriction
/// — never during resolution.
///
/// The first five fields mirrored flox's documented `[services]` schema,
/// which is the contract this depends on (deliberately, over flox's
/// *undocumented* generated `service-config.yaml` — see
/// `add-flox-services` design.md decision 1). Dropping any of them is a
/// correctness bug, not a simplification: a service whose port comes
/// from `vars` starts on the wrong port if `vars` is ignored, and a
/// daemon reaped without its `shutdown` command is killed rather than
/// stopped.
///
/// The rest were added by `add-devenv-services` for a provider whose
/// schema exceeds flox's. They are deliberately **concepts** rather than
/// either provider's field names, and deliberately not the supervisor's
/// vocabulary either: `decouple-service-supervisor` put the supervisor
/// behind a seam, and filling this type with process-compose's names
/// would undo that in the one place every provider touches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceDecl {
    pub name: String,
    pub command: String,
    /// Environment variables scoped to this service alone, layered over
    /// the sandbox's captured environment.
    pub vars: BTreeMap<String, String>,
    /// flox's `is-daemon`: the command backgrounds itself instead of
    /// staying in the foreground. Such a service cannot be supervised by
    /// watching the spawned process — it exits immediately by design —
    /// and must be stopped via [`Shutdown::Command`].
    ///
    /// flox's concept, and still only flox's: devenv has nothing
    /// equivalent and always reports `false`. Named after the provider
    /// that has it rather than generalized into something no other
    /// provider means.
    pub is_daemon: bool,
    /// Where to run the command, when the provider says. `None` means
    /// the supervisor's own default, which is the sandbox's project
    /// root.
    pub working_dir: Option<String>,
    /// Names of other services in the same declaration set that must
    /// start first.
    ///
    /// Names, not provider-specific references: a provider whose own
    /// ordering vocabulary is richer than "this service, before that
    /// one" is responsible for reducing it to this or refusing, because
    /// this is what a supervisor can be asked for. devenv's task-graph
    /// edges are reduced in `devenv::ordering_dependencies`, which
    /// refuses every form it cannot honour faithfully.
    pub depends_on: Vec<String>,
    /// What to do when the service exits.
    ///
    /// `Never` is both the default and what a provider declaring nothing
    /// gets — see [`RestartPolicy`] for why that is not the same as
    /// devcroft having no opinion.
    pub restart: RestartPolicy,
    /// How to stop the service.
    pub shutdown: Shutdown,
    /// How to tell the service is ready to serve, where the provider
    /// says.
    ///
    /// `None` means the only condition available is "started", and a
    /// dependent service waits for that. It is not the same as "ready
    /// immediately" — it is the absence of any way to know.
    pub readiness: Option<Readiness>,
}

/// When a service is ready to serve, as opposed to merely started.
///
/// The distinction is the whole reason this exists: a spawned process is
/// not a process that can answer, and the gap between the two is where a
/// dependent service fails — against a database whose socket is not open
/// yet, most often.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Readiness {
    pub probe: Probe,
    /// Seconds before the first probe.
    pub initial_delay: u32,
    /// Seconds between probes.
    pub period: u32,
    /// Seconds before one probe is given up on.
    pub probe_timeout: u32,
    /// Consecutive successes needed before the service counts as ready.
    pub success_threshold: u32,
    /// Consecutive failures before it counts as unhealthy.
    pub failure_threshold: u32,
}

/// How readiness is tested.
///
/// An enum because a service is ready by **one** means; the timing in
/// [`Readiness`] applies whichever it is. Two optional probe fields would
/// permit both set and neither meaningful — the same reasoning that made
/// [`Shutdown`] an enum.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Probe {
    /// Ready when this command exits zero.
    Command(String),
    /// Ready when this endpoint answers.
    Http {
        host: String,
        port: u16,
        path: String,
        scheme: String,
    },
}

/// What the supervisor does when a service exits.
///
/// **`Never` is devcroft's default and stays that way**
/// (`add-flox-services` design.md decision 3: a crashed service stays
/// dead and is reported, because a flapping database is worse than a
/// visibly dead one for the agent-fleet case services exist to serve).
///
/// That decision was made when no supported provider declared a restart
/// policy at all — flox's `[services]` schema has no such field — so it
/// chose devcroft's default *in the absence of a declaration*. It did
/// not choose to override one. A provider that declares a policy gets
/// what it declared (`add-devenv-services` design.md decision 2b); a
/// provider that declares nothing still gets `Never`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RestartPolicy {
    #[default]
    Never,
    /// Restart on a non-zero exit, at most `max` times.
    OnFailure {
        max: u32,
    },
    Always {
        max: u32,
    },
}

/// How a service is stopped.
///
/// An enum rather than a pair of optional fields, because the two
/// providers stop a service by genuinely different mechanisms and a pair
/// of `Option`s would let both be set and neither be meaningful
/// (`add-devenv-services` design.md decision 2).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Shutdown {
    /// Signal it and wait for the supervisor's own default grace period.
    #[default]
    Default,
    /// flox's `shutdown.command`: how to stop a service that
    /// backgrounds itself. Required in practice whenever
    /// [`ServiceDecl::is_daemon`] is set, since killing the
    /// (already-exited) launcher stops nothing.
    Command(String),
    /// devenv's `shutdown.{signal,grace}`: which signal to send, and how
    /// many seconds to wait before escalating.
    Signal { signal: i32, grace: u64 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderError {
    /// `env.provider` names something devcroft will never support —
    /// there is no non-reproducible mode.
    OutOfScope { name: String, reason: &'static str },
    /// `env.provider` names a single-ecosystem toolchain manager, which
    /// cannot deliver devcroft's reproducibility guarantees.
    VersionManager { name: String, reason: &'static str },
    /// `env.provider` names a provider on the roadmap but not yet built.
    NotYetSupported { name: String, reason: &'static str },
    /// `env.provider` names something devcroft has no record of at all.
    Unknown { name: String },
    /// `env.provider = "swift"` in a standard build: the native macOS Swift
    /// provider grants the host's Xcode or Command Line Tools tree, whose
    /// `usr/bin` would become executable inside the sandbox, so it is left
    /// out of the standard build (`exclude-swift-from-standard-build`).
    /// Never a fallback to another provider.
    NativeSwiftExcluded,
    /// The provider binary (e.g. `flox`, `nix`) is not on `PATH`.
    MissingBinary {
        provider: &'static str,
        hint: &'static str,
    },
    /// The project has no provider environment to activate (e.g. no
    /// `.flox/`, no `flake.nix`) — a missing environment, not a missing
    /// feature.
    NoEnvironment {
        provider: &'static str,
        hint: &'static str,
    },
    /// A nix flake that declares no development environment for this
    /// platform (`devShells.<system>.default`). Distinct from
    /// [`ProviderError::NoEnvironment`]: the flake is there, but it may
    /// exist only for packaging, and devcroft does not substitute a
    /// package's build environment for a development one (nix itself
    /// would, which is why the shell is named explicitly).
    NoDevShell { system: String },
    /// The provider has an environment definition but no lockfile pinning
    /// it (e.g. `flake.nix` without `flake.lock`) — distinct from
    /// [`ProviderError::NoEnvironment`] because the fix is "lock it", not
    /// "create it".
    MissingLock {
        provider: &'static str,
        hint: &'static str,
    },
    /// `env.provider` names a provider that fails the qualification test
    /// (`docs/decisions.md` §1) for a project a *qualifying* provider
    /// already covers — so the weaker guarantee buys nothing.
    ///
    /// Distinct from every rejection above, which are about the provider
    /// alone. This one is about the provider **and this project
    /// together**: the same name is correct for a different project in
    /// the next directory.
    CoveredByQualifiedProvider {
        provider: &'static str,
        reason: String,
    },
    /// The provider's own resolution failed (activation error, unreadable
    /// manifest, etc).
    ResolutionFailed(String),
    /// The activation script failed in the provisioning process
    /// (`sandbox-provisioning`): the message says whether the provisioning
    /// policy refused it something, and names what (`lifecycle::attribution`).
    /// This layer rather than `keeper`'s, which it was while the script ran in
    /// the keeper: it is the environment that failed to provision, and no
    /// keeper has started.
    Provisioning(String),
    /// An artifact provider's installer failed in the materialization
    /// process (`add-confined-materialization` C9): the message says whether
    /// the materialization policy refused it something, and names what. Exit
    /// code 3, before any keeper starts.
    Materialization(String),
    /// The user's tooling layer could not be used (`crate::tooling`): not
    /// found, not locked, not closure-tier, or its own resolution failed.
    /// Its own variant so the message says it is the *layer* that failed,
    /// not the project's environment, which a reader would otherwise go and
    /// inspect.
    ToolsLayer(String),
}

impl fmt::Display for ProviderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProviderError::OutOfScope { name, reason } => {
                write!(f, "provider `{name}` is out of scope: {reason}")
            }
            ProviderError::VersionManager { name, reason } => {
                write!(f, "provider `{name}` is not supported: {reason}")
            }
            ProviderError::NotYetSupported { name, reason } => {
                write!(f, "provider `{name}` is not yet supported: {reason}")
            }
            ProviderError::Unknown { name } => {
                write!(
                    f,
                    "unknown provider `{name}`; devcroft supports `flox`, `nix`, `devbox`, \
                     `devenv`, `mise` and `pixi`"
                )
            }
            ProviderError::NativeSwiftExcluded => write!(
                f,
                "provider `swift` is not in this build: the native macOS Swift provider uses \
                 the host's Xcode or Command Line Tools, whose shell and utilities would run \
                 inside the sandbox, and devcroft keeps host shells and userland out; for a \
                 portable Swift package, use `provider = \"nix\"` or `provider = \"flox\"` \
                 with a Swift toolchain from the lock"
            ),
            ProviderError::CoveredByQualifiedProvider { provider, reason } => write!(
                f,
                "provider `{provider}` is refused for this project: {reason}"
            ),
            ProviderError::MissingBinary { provider, hint } => write!(
                f,
                "`{provider}` is not installed or not on PATH; run `{hint}`"
            ),
            ProviderError::NoEnvironment { provider, hint } => write!(
                f,
                "no {provider} environment found in this project; run `{hint}`"
            ),
            ProviderError::NoDevShell { system } => write!(
                f,
                "this project's flake declares no Nix development environment for {system}: \
                 it has no `devShells.{system}.default`, and devcroft does not use a package's \
                 build environment in its place; declare `devShells.{system}.default` in flake.nix"
            ),
            ProviderError::MissingLock { provider, hint } => write!(
                f,
                "no lockfile found for the {provider} environment; run `{hint}`"
            ),
            ProviderError::ResolutionFailed(msg) => write!(f, "provider resolution failed: {msg}"),
            ProviderError::Provisioning(msg) => write!(f, "provisioning: {msg}"),
            ProviderError::Materialization(msg) => write!(f, "materialization: {msg}"),
            ProviderError::ToolsLayer(msg) => write!(f, "tooling layer: {msg}"),
        }
    }
}

impl std::error::Error for ProviderError {}

/// The guarantee a provider's resolved environment carries.
///
/// `docs/decisions.md` §1 has described these two tiers since before any
/// provider existed, with the standing rule that "the tier is always
/// visible in `status` and once at `up`" and that devcroft "does not
/// market two different guarantees under one word". It was never a value
/// in the code because flox, nix and devbox are all `Closure` and the
/// distinction had nothing to distinguish. `add-swift-provider` is the
/// first `Artifact` provider, which is what gave the sentence content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    /// Identical behavior, transitive: the store hashes the entire
    /// dependency graph including libc (flox, nix, devbox).
    Closure,
    /// Identical downloaded artifacts, host-linked runtime. Integrity of
    /// what was fetched is guaranteed; behavior still depends on host
    /// libraries, which such a provider must declare as its own grants
    /// (`own-policy-baseline` — the baseline grants no host library
    /// paths).
    Artifact,
}

impl Tier {
    /// The word `status` and `up` print.
    pub fn as_str(self) -> &'static str {
        match self {
            Tier::Closure => "closure",
            Tier::Artifact => "artifact",
        }
    }

    /// The user-facing line. The artifact tier never prints as a bare
    /// word: "artifact" names the tier without saying what it costs, and
    /// the cost — a runtime linked against host libraries, so behavior
    /// depends on the host — is the entire reason the two tiers are
    /// distinguished at all.
    pub fn describe(self) -> &'static str {
        match self {
            Tier::Closure => "closure (identical behavior, transitive)",
            Tier::Artifact => {
                "artifact (identical downloaded artifacts; runtime links against host \
libraries, so behavior depends on this host)"
            }
        }
    }
}

/// Whether a provider may resolve an untrusted checkout (`add-manifest-approval` D12).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UntrustedProviderPolicy {
    /// Evaluates repository definitions host-side (nix, flox, devbox, devenv).
    RefuseEvaluator,
    /// Downloads from repository-chosen URLs (mise).
    RefuseDynamicUrls,
    /// May qualify later, but has not passed untrusted sentinel qualification (pixi).
    RefuseUnqualified,
    /// Qualified safe (or synthetic test-only fixture).
    Allowed,
}

/// What a provider's resolution runs and with what authority
/// ([`ProviderKind::resolution_reach`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolutionReach {
    pub runs: &'static str,
    /// What from the repository is interpreted, and how.
    pub evaluates: &'static str,
    /// Package-manager authority it holds, if any.
    pub authority: Option<&'static str>,
    /// Whether what it runs from the project's lock runs confined, under the
    /// materialization policy (`add-confined-materialization` C1), rather
    /// than host-side before any boundary exists.
    pub confined: bool,
}

/// The validated, canonical provider names devcroft can actually resolve.
/// Everything downstream that needs to run *a* provider (as opposed to
/// merely validating the manifest's `env.provider` string) goes through
/// this — `up`'s activation capture and `status`'s staleness check both
/// dispatch off the same enum, so a fourth provider is added here once
/// rather than at every call site.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderKind {
    Flox,
    Nix,
    Devbox,
    Devenv,
    #[cfg(feature = "research-swift-provider")]
    Swift,
    Mise,
    Pixi,
}

impl ProviderKind {
    /// `name` must already be validated and normalized (see
    /// [`validate_provider`], [`normalize_provider_name`]) — this only
    /// ever sees `"flox"`, `"nix"`, `"devbox"`, or `"devenv"` in
    /// practice, since
    /// `config::parse` is the sole place a `Manifest` is constructed.
    /// Returns [`ProviderError::Unknown`] rather than panicking so a
    /// manifest built by a test or another caller that skipped validation
    /// still fails through the normal error contract instead of crashing.
    pub fn from_name(name: &str) -> Result<Self, ProviderError> {
        match name {
            "flox" => Ok(ProviderKind::Flox),
            "nix" => Ok(ProviderKind::Nix),
            "devbox" => Ok(ProviderKind::Devbox),
            "devenv" => Ok(ProviderKind::Devenv),
            #[cfg(feature = "research-swift-provider")]
            "swift" => Ok(ProviderKind::Swift),
            "mise" => Ok(ProviderKind::Mise),
            "pixi" => Ok(ProviderKind::Pixi),
            other => Err(ProviderError::Unknown {
                name: other.to_string(),
            }),
        }
    }

    /// The `Origin::Provider` tag for this provider's grants — a
    /// `&'static str` rather than the manifest's runtime `String`, so
    /// `policy::compile`'s output can borrow it directly. Used both at
    /// `up` (attributing a provider's store grants in the compiled
    /// policy handed to `to_capability_set`) and by `policy --render`/
    /// `why`'s after-the-fact reconstruction from recorded state.
    pub fn static_name(self) -> &'static str {
        match self {
            ProviderKind::Flox => "flox",
            ProviderKind::Nix => "nix",
            ProviderKind::Devbox => "devbox",
            ProviderKind::Devenv => "devenv",
            #[cfg(feature = "research-swift-provider")]
            ProviderKind::Swift => "swift",
            ProviderKind::Mise => "mise",
            ProviderKind::Pixi => "pixi",
        }
    }

    /// Whether this provider may resolve an untrusted checkout (`add-manifest-approval` D12).
    pub fn untrusted_checkout_policy(self) -> UntrustedProviderPolicy {
        match self {
            ProviderKind::Nix
            | ProviderKind::Flox
            | ProviderKind::Devbox
            | ProviderKind::Devenv => UntrustedProviderPolicy::RefuseEvaluator,
            ProviderKind::Mise => UntrustedProviderPolicy::RefuseDynamicUrls,
            ProviderKind::Pixi => UntrustedProviderPolicy::RefuseUnqualified,
            #[cfg(feature = "research-swift-provider")]
            ProviderKind::Swift => UntrustedProviderPolicy::RefuseUnqualified,
        }
    }

    /// What this provider's resolution reaches: the trusted half of
    /// provisioning, which runs host-side at `up` before any boundary
    /// exists, and is therefore *not* governed by the provisioning policy
    /// (`sandbox-provisioning` P2b, P6). Rendered by `policy --render` so
    /// that what holds package-manager authority is inspectable rather
    /// than implied — and so that it is visibly not the activation script.
    pub fn resolution_reach(self) -> ResolutionReach {
        const DAEMON: Option<&str> =
            Some("the Nix daemon, to realise packages; the store stays read-only to every sandbox");
        match self {
            ProviderKind::Pixi => ResolutionReach {
                runs: "`pixi install --locked` and `pixi shell-hook` (text) on a byte copy of the \
                       manifest and lock, confined, under an environment devcroft builds; \
                       host-side, only `pixi --version`",
                evaluates: "the lock, as data; Conda and PyPI packages from any HTTPS channel; \
                            activation runs in confined provisioning",
                authority: None,
                confined: true,
            },
            ProviderKind::Mise => ResolutionReach {
                runs: "`mise install --locked` and `mise env --json` on a derived tools-only \
                       definition, confined; host-side, only `mise --version`",
                evaluates: "the lock's tools, any backend; project env runs in confined provisioning",
                authority: None,
                confined: true,
            },
            ProviderKind::Flox => ResolutionReach {
                runs: "`flox activate` on a copy of the environment with `[hook]` removed \
                       (.devcroft/flox-env-*)",
                evaluates: "the manifest and lock, as data; no project shell — `[hook]` runs in \
                            provisioning, `[profile]` never",
                authority: DAEMON,
                confined: false,
            },
            ProviderKind::Nix => ResolutionReach {
                runs: "`nix flake metadata`, then `nix print-dev-env --json` on the named devShell",
                evaluates: "flake.nix, the repository's Nix, in Nix's own evaluator; no project \
                            shell — `shellHook` is returned as data and never run",
                authority: DAEMON,
                confined: false,
            },
            ProviderKind::Devbox => ResolutionReach {
                runs: "`devbox shellenv --pure`",
                evaluates: "devbox.json and devbox.lock, as data; `init_hook` never runs",
                authority: DAEMON,
                confined: false,
            },
            ProviderKind::Devenv => ResolutionReach {
                runs: "`devenv build shell`, `devenv eval enterShell`, `devenv eval processes`",
                evaluates: "devenv.nix, the repository's Nix, in Nix's own evaluator; no project \
                            shell — `enterShell` runs in provisioning",
                authority: DAEMON,
                confined: false,
            },
            #[cfg(feature = "research-swift-provider")]
            ProviderKind::Swift => ResolutionReach {
                runs: "`swift -print-target-info`, `xcode-select -p`, `xcrun`",
                evaluates: "no project file: Package.swift is not opened",
                authority: None,
                confined: false,
            },
        }
    }

    /// The guarantee tier this provider delivers.
    ///
    /// **A value the provider supplies, never inferred.** The obvious
    /// shortcut — decide from whether `read_only_grants` contains a store
    /// path — is a heuristic standing in for a fact the provider already
    /// knows, and it would silently reclassify a closure provider whose
    /// store lives somewhere unusual. `docs/decisions.md` §1 requires the
    /// tier to be user-visible; that is only honest if it is also
    /// authoritative.
    pub fn tier(self) -> Tier {
        match self {
            ProviderKind::Flox
            | ProviderKind::Nix
            | ProviderKind::Devbox
            | ProviderKind::Devenv => Tier::Closure,
            ProviderKind::Mise | ProviderKind::Pixi => Tier::Artifact,
            #[cfg(feature = "research-swift-provider")]
            ProviderKind::Swift => Tier::Artifact,
        }
    }

    /// Why this provider runs on the host's shell and userland on purpose,
    /// or `None` for every provider that gets devcroft's runtime
    /// (`add-own-userland` D5: one declared native exception).
    ///
    /// Like [`ProviderKind::tier`], a fact the provider states, never
    /// inferred from its grants. `up`, `status` and `policy --render` show
    /// it with its reason, and the host files it reaches are recorded
    /// `native:<provider>` rather than warned about one by one.
    pub fn native(self) -> Option<&'static str> {
        #[cfg(feature = "research-swift-provider")]
        if self == ProviderKind::Swift {
            return Some(SWIFT_NATIVE_REASON);
        }
        None
    }
}

/// Swift's native-mode reason (`add-own-userland` D5). Every part of it was
/// measured: Xcode's `xcrun` runs `sh -c` and reads `/var/select/sh`, the
/// provider's own shim is `#!/bin/sh`, and `codesign` lives in `/usr/bin`.
/// Apple-signed binaries strip `DYLD_*`, so a toolchain that is native
/// for some names and devcroft's for others is not possible on macOS.
#[cfg(feature = "research-swift-provider")]
pub const SWIFT_NATIVE_REASON: &str = "Xcode's toolchain runs the host's /bin/sh (xcrun runs      `sh -c` and reads /var/select/sh) and its signing tools live in /usr/bin, so this      sandbox uses the host's shell and userland rather than devcroft's runtime";

impl Provider for ProviderKind {
    fn resolve(&self, project_root: &Path) -> Result<Resolution, ProviderError> {
        match self {
            ProviderKind::Flox => FloxProvider.resolve(project_root),
            ProviderKind::Nix => NixProvider.resolve(project_root),
            ProviderKind::Devbox => DevboxProvider.resolve(project_root),
            ProviderKind::Devenv => DevenvProvider.resolve(project_root),
            #[cfg(feature = "research-swift-provider")]
            ProviderKind::Swift => SwiftProvider.resolve(project_root),
            ProviderKind::Mise => mise::resolve(project_root, false, None),
            ProviderKind::Pixi => pixi::resolve(project_root, None),
        }
    }
}

/// What `up` hands a provider that materializes its object confined
/// (`add-confined-materialization` C1): mise and pixi.
pub struct Materialization<'a> {
    /// The sandbox, named in an attributed failure's `devcroft logs`.
    pub sandbox: &'a str,
    /// The sandbox's compiled policy, whose baseline the materialization
    /// policy keeps.
    pub policy: &'a crate::policy::CompiledPolicy,
    /// The sandbox's private state directory: the materialization proxy's
    /// socket and log, the mount view's scratch and the runtime live here.
    pub state: &'a Path,
    /// The project root. On Linux the installer's rebuilt CA bundle is written
    /// to the sandbox's artifact directory under it, where `up` writes the
    /// session's (`crate::trust_store`), and never to `state`: that lies under
    /// devcroft's baseline-denied data directory, so a grant there is refused.
    pub project_root: &'a Path,
    /// The sandbox's log, which `devcroft logs` reads: the installer's output
    /// goes here.
    pub log: &'a Path,
    /// devcroft's own binary, which runs `__materialize`.
    pub exe: &'a Path,
    /// The user's `[[credentials.broker]]` entries. A provider passes on the
    /// ones whose host its lock reaches (`materialize::needed_brokers`).
    pub brokers: &'a [crate::config::BrokerDecl],
}

/// Everything `up` needs from a provider, in one place.
///
/// **Why this exists separately from [`Provider`]:** `up` reaches the
/// provider through more than resolution. It resolves the environment, it
/// fingerprints the environment definition for staleness, and it needs the
/// provider's static name to attribute compiled rules with
/// `Origin::Provider`. Only the first of those is on `Provider`; the other
/// two are free functions that dispatch on the provider *name*, so a caller
/// wanting to supply its own provider had to reach three different places
/// and could quietly cover only one of them.
///
/// `up` therefore takes a `&dyn ProviderEntry` rather than a
/// `ProviderKind`, and `ProviderKind`'s impl below is the one the published
/// binary uses. A test fixture supplies its own without `up` growing a
/// branch, and — the point — without any of `up`'s enforcement steps being
/// bypassed to get there (`provider-injection-seam`: "the injected path is
/// the enforcement path").
///
/// **Not on this trait, deliberately:** the fourth place `up` touches
/// provider-shaped state is
/// [`services_declared_by_flox`], and it is not dispatch. It probes the
/// *project root* for a flox environment declaring services no matter which
/// provider the manifest names — that asymmetry is the whole point of the
/// check — so it is a property of the project, not of the provider, and
/// abstracting it would misdescribe what it does.
pub trait ProviderEntry {
    /// Capture the activation env diff and the store paths to grant.
    fn resolve(&self, project_root: &Path) -> Result<Resolution, ProviderError>;

    /// Lifecycle context for providers whose unsupported project services can
    /// be skipped explicitly. Test providers retain the original seam by default.
    fn resolve_for_up(
        &self,
        project_root: &Path,
        _skip_hooks: bool,
        _sandbox_paths: Option<(&Path, &Path)>,
        _materialization: &Materialization<'_>,
    ) -> Result<Resolution, ProviderError> {
        self.resolve(project_root)
    }

    /// Content fingerprint of the environment definition, for staleness.
    fn fingerprint(&self, project_root: &Path) -> Result<String, ProviderError>;

    /// The guarantee tier this provider delivers, so an injected
    /// provider must answer it too rather than letting `up` re-derive it
    /// from a name the seam exists to bypass.
    fn tier(&self) -> Tier;

    /// The name compiled rules are attributed to (`Origin::Provider`), and
    /// the one `status` records. `&'static str` because `Origin` carries
    /// one and because it must be a name a real provider could produce —
    /// see `provider-injection-seam`: no origin token may exist that a real
    /// provider could not emit.
    fn static_name(&self) -> &'static str;

    /// The provider's native-mode reason ([`ProviderKind::native`]).
    ///
    /// Defaulted, unlike [`ProviderEntry::tier`], because forgetting it
    /// fails in the safe direction: a provider that does not say it is
    /// native gets the runtime, and any host file it still reaches is
    /// recorded `host:` and warned about rather than hidden.
    fn native(&self) -> Option<&'static str> {
        None
    }

    fn macos_sdk_grant(&self, _project_root: &Path) -> Result<Option<String>, ProviderError> {
        Ok(None)
    }

    /// [`Self::macos_sdk_grant`], using the sanitized effective `[env.pixi]`
    /// selection rather than re-reading raw `devcroft.toml` off disk
    /// (`add-manifest-approval` D5).
    fn macos_sdk_grant_effective(
        &self,
        project_root: &Path,
        _effective_pixi: Option<&crate::config::PixiSelection>,
    ) -> Result<Option<String>, ProviderError> {
        self.macos_sdk_grant(project_root)
    }

    /// Whether this provider may resolve an untrusted checkout (`add-manifest-approval` D12).
    fn untrusted_checkout_policy(&self) -> UntrustedProviderPolicy {
        UntrustedProviderPolicy::RefuseUnqualified
    }

    /// Like [`Self::resolve_for_up`], passing the sanitized effective manifest
    /// so providers never re-read unapplied keys from raw `devcroft.toml`
    /// (`add-manifest-approval` D5).
    fn resolve_for_effective_up(
        &self,
        project_root: &Path,
        skip_hooks: bool,
        sandbox_paths: Option<(&Path, &Path)>,
        materialization: &Materialization<'_>,
        _effective_manifest: &crate::config::Manifest,
    ) -> Result<Resolution, ProviderError> {
        self.resolve_for_up(project_root, skip_hooks, sandbox_paths, materialization)
    }
}

impl ProviderEntry for ProviderKind {
    fn untrusted_checkout_policy(&self) -> UntrustedProviderPolicy {
        ProviderKind::untrusted_checkout_policy(*self)
    }

    fn resolve_for_effective_up(
        &self,
        project_root: &Path,
        skip_hooks: bool,
        sandbox_paths: Option<(&Path, &Path)>,
        materialization: &Materialization<'_>,
        effective_manifest: &crate::config::Manifest,
    ) -> Result<Resolution, ProviderError> {
        match self {
            ProviderKind::Pixi => pixi::resolve_effective(
                project_root,
                Some(materialization),
                effective_manifest.env.pixi.as_ref(),
            ),
            _ => self.resolve_for_up(project_root, skip_hooks, sandbox_paths, materialization),
        }
    }

    fn macos_sdk_grant_effective(
        &self,
        _project_root: &Path,
        effective_pixi: Option<&crate::config::PixiSelection>,
    ) -> Result<Option<String>, ProviderError> {
        match self {
            ProviderKind::Pixi => pixi::macos_sdk_grant_effective(effective_pixi),
            _ => Ok(None),
        }
    }

    fn resolve_for_up(
        &self,
        project_root: &Path,
        skip_hooks: bool,
        sandbox_paths: Option<(&Path, &Path)>,
        materialization: &Materialization<'_>,
    ) -> Result<Resolution, ProviderError> {
        match self {
            ProviderKind::Mise => mise::resolve(project_root, skip_hooks, Some(materialization)),
            ProviderKind::Pixi => pixi::resolve(project_root, Some(materialization)),
            ProviderKind::Devenv => DevenvProvider.resolve_scoped(project_root, sandbox_paths),
            _ => Provider::resolve(self, project_root),
        }
    }
    fn resolve(&self, project_root: &Path) -> Result<Resolution, ProviderError> {
        Provider::resolve(self, project_root)
    }

    fn fingerprint(&self, project_root: &Path) -> Result<String, ProviderError> {
        manifest_fingerprint(ProviderKind::static_name(*self), project_root)
    }

    fn static_name(&self) -> &'static str {
        ProviderKind::static_name(*self)
    }

    fn tier(&self) -> Tier {
        ProviderKind::tier(*self)
    }

    fn native(&self) -> Option<&'static str> {
        ProviderKind::native(*self)
    }

    fn macos_sdk_grant(&self, project_root: &Path) -> Result<Option<String>, ProviderError> {
        match self {
            ProviderKind::Pixi => pixi::macos_sdk_grant(project_root),
            _ => Ok(None),
        }
    }
}

/// Service names this project's flox environment declares, regardless of
/// which provider the manifest actually names — see
/// `flox::declared_service_names` for why that asymmetry is deliberate.
///
/// Lives here rather than being called as `flox::…` from `lifecycle` so
/// the provider modules stay private to this one, matching how every
/// other cross-module provider call is routed.
pub fn services_declared_by_flox(project_root: &Path) -> Vec<String> {
    flox::declared_service_names(project_root)
}

/// Whether a SwiftPM package at `project_root` shows filesystem evidence
/// that it needs Apple platforms — an unguarded import of an Apple-only
/// module, or an Apple project artifact (`Info.plist`, `.entitlements`,
/// `.xcodeproj`, an asset catalog).
///
/// Exposed for `init`, which must not generate a manifest naming `swift`
/// for a project the provider would then refuse at `up`
/// (`swift::ensure_macos_dependent`).
///
/// **A subset of the provider's own gate, and deliberately the cheap
/// half.** The full check also accepts a linked Apple framework, but
/// reading that means `swift package dump-package`, which compiles and
/// runs `Package.swift`. `init` runs on a repository the user may have
/// just cloned and has no business executing its code — so it uses the
/// scan, which reads files and executes nothing.
///
/// The two therefore disagree in exactly one direction: a package that
/// links a framework but imports no Apple module gets `flox` from `init`
/// and would be accepted by `up`. That is the safe direction — `init`
/// suggests the *stronger* provider, and the user can still choose
/// `swift` themselves.
#[cfg(feature = "research-swift-provider")]
pub fn swift_package_needs_apple_platforms(project_root: &Path) -> bool {
    !swift::scan_apple_evidence(project_root).is_empty()
}

/// Content fingerprint of the environment definition `provider` names, for
/// staleness detection — dispatches to the matching provider's own
/// fingerprint (flox: `manifest.toml` + lockfile; nix: `flake.nix` +
/// `flake.lock`; devbox: `devbox.json` + `devbox.lock`; devenv:
/// `devenv.nix` + `devenv.yaml` + `devenv.lock`).
pub fn manifest_fingerprint(provider: &str, project_root: &Path) -> Result<String, ProviderError> {
    match ProviderKind::from_name(provider)? {
        ProviderKind::Flox => flox::manifest_fingerprint(project_root),
        ProviderKind::Nix => nix::flake_fingerprint(project_root),
        ProviderKind::Devbox => devbox::devbox_fingerprint(project_root),
        ProviderKind::Devenv => devenv::devenv_fingerprint(project_root),
        #[cfg(feature = "research-swift-provider")]
        ProviderKind::Swift => swift::package_fingerprint(project_root),
        ProviderKind::Mise => mise::fingerprint(project_root),
        ProviderKind::Pixi => pixi::fingerprint(project_root),
    }
}

/// Whether `provider`'s environment has changed since `recorded` was
/// captured (spec: "Stale environment after manifest/flake change").
pub fn is_stale(
    provider: &str,
    project_root: &Path,
    recorded: &str,
) -> Result<bool, ProviderError> {
    Ok(manifest_fingerprint(provider, project_root)? != recorded)
}

#[cfg(test)]
mod tier_tests {
    use super::*;

    /// The tier is a fact each provider states, so the test states it
    /// per provider rather than asserting a rule that would pass a
    /// wrong implementation.
    #[test]
    fn every_provider_reports_its_tier() {
        assert_eq!(ProviderKind::Flox.tier(), Tier::Closure);
        assert_eq!(ProviderKind::Nix.tier(), Tier::Closure);
        assert_eq!(ProviderKind::Devbox.tier(), Tier::Closure);
        assert_eq!(ProviderKind::Mise.tier(), Tier::Artifact);
        assert_eq!(ProviderKind::Pixi.tier(), Tier::Artifact);
    }

    #[cfg(feature = "research-swift-provider")]
    #[test]
    fn swift_dispatches_by_name_and_keeps_its_own_origin_token() {
        assert_eq!(
            ProviderKind::from_name("swift").unwrap(),
            ProviderKind::Swift
        );
        assert_eq!(ProviderKind::Swift.static_name(), "swift");
    }

    /// The artifact tier must never render as the bare word: "artifact"
    /// names the tier without saying what it costs, and the cost — a
    /// host-linked runtime — is the only reason the two tiers are
    /// distinguished. A user comparing two sandboxes has to be able to
    /// read the difference, not look it up.
    #[test]
    fn the_artifact_tier_names_its_cost_rather_than_only_itself() {
        let described = Tier::Artifact.describe();
        assert!(described.contains("artifact"));
        assert!(
            described.contains("host"),
            "the artifact line must say the runtime is host-linked; got: {described}"
        );
        assert!(
            !described.contains('\n'),
            "the tier is one line; got: {described:?}"
        );
        assert!(Tier::Closure.describe().contains("closure"));
        assert_eq!(Tier::Artifact.as_str(), "artifact");
        assert_eq!(Tier::Closure.as_str(), "closure");
    }
}
