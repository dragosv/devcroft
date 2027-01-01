//! `up` (task 4.2): design.md decision 1's supervisor sequence — create
//! the listener, resolve the environment, compile the policy, spawn the
//! keeper under nono with the listener fd inherited, wait for it to come
//! up. Idempotent by default; `--recreate` forces a full teardown and
//! re-resolution.

use std::fmt;
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::config::Manifest;
use crate::policy;
use crate::provider::{ProviderError, ProviderKind, Resolution, ServiceSupport};

use super::attribution;
use super::hooks;
use super::state::{self, Health, StatePaths};
use super::terminate::GRACE_PERIOD as TERMINATE_GRACE_PERIOD;

const KEEPER_START_TIMEOUT: Duration = Duration::from_secs(10);

/// Valid OpenSSH port-forwarding hint for a sandbox with its own network
/// namespace (`add-ux-diagnostics` D1, `prepare-v1-release` 4.3).
/// `devcroft ssh` accepts only `[--no-up] [name]`, so port forwarding uses
/// OpenSSH directly against the `<name>.devcroft` host alias from
/// `devcroft ssh-config`.
pub(crate) fn ssh_tunnel_hint(sandbox_name: &str) -> String {
    format!("ssh -L <local>:127.0.0.1:<port> -N {sandbox_name}.devcroft")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpOutcome {
    /// A healthy keeper already existed; nothing was done (spec: "Up on a
    /// healthy sandbox").
    AlreadyUp,
    /// State existed but the keeper was dead/unresponsive; it was cleared
    /// and a fresh keeper started (spec: "Recovery after host reboot").
    Recovered,
    /// No prior state; started clean.
    Started,
    /// `--recreate`: any existing keeper was torn down and everything was
    /// re-resolved and recompiled from scratch.
    Recreated,
}

#[derive(Debug, Clone)]
pub struct UpAgentOptions<'a> {
    pub flags: &'a crate::agent_package::AgentCliFlags,
    pub user_config: &'a crate::config::UserConfig,
    pub catalog: &'a crate::agent_package::Catalog,
    pub cwd: &'a Path,
    pub manifest_sandbox_name: &'a str,
    pub materialize_opts: crate::agent_package::store::MaterializeOptions,
    pub store: Option<&'a crate::agent_package::AgentStore>,
    pub credential_opts: Option<&'a crate::agent_package::CredentialCmdOptions>,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct UpOptions<'a> {
    pub recreate: bool,
    /// Lifecycle spec's "Hooks run inside the boundary" requirement: a
    /// failing hook fails `up` unless this is set, in which case hooks
    /// (both `post_create` and `post_start`) are not run at all rather
    /// than run-and-ignored.
    pub skip_hooks: bool,
    /// The user's tooling layer, already selected (`crate::tooling::select`):
    /// `up` composes in what it is handed and reads no user configuration
    /// itself, so a caller that passes none gets exactly the sandbox it got
    /// before layers existed.
    pub tools: Option<&'a crate::tooling::Layer>,
    /// Variables the user's configuration asks for from the invoking shell
    /// (`[credentials] env`), as the CLI read them. A name not set in this
    /// shell fails `up` before any state exists, rather than starting a
    /// sandbox whose agent fails to authenticate later (`lifecycle` spec:
    /// "Tooling and credentials resolve before restriction").
    pub credentials: &'a [String],
    /// Credentials the egress proxy injects (`[[credentials.broker]]`):
    /// the sandbox gets a placeholder and an endpoint, the proxy the value,
    /// read from this shell (`add-agent-workload` 4b).
    pub brokers: &'a [crate::config::BrokerDecl],
    /// Selected agent recipe configuration & host-side resolution options
    /// (`add-agent-packages` Task 2.6).
    pub agent: Option<&'a UpAgentOptions<'a>>,
}

#[derive(Debug)]
pub enum UpError {
    State(io::Error),
    /// CLAUDE.md's error contract layer `config` (exit 2): the compiled
    /// policy cannot be enforced as written — today this only ever means
    /// `policy::CapabilitySetError::DenyOverlapsAllow`, a manifest (or
    /// baseline) deny rule Landlock cannot express because a broader
    /// allow already covers it (`use-nono-library` task 2). A config-time
    /// problem, not a provider/backend/keeper one, so it gets its own
    /// layer rather than being folded into `Keeper`.
    Policy(String),
    /// Also CLAUDE.md's `config` layer (exit 2), but for a manifest that
    /// cannot be *realized on this host* rather than one whose policy
    /// cannot be compiled — today, a project path deep enough that the
    /// service supervisor's socket would exceed the OS `sun_path` limit.
    /// Same layer and exit code as [`UpError::Policy`], kept separate
    /// because the cause and the fix are unrelated.
    Config(String),
    Provider(ProviderError),
    /// CLAUDE.md's error contract names `backend` as its own layer
    /// (exit code 4) — unreachable before `add-hardened-tier`, since the
    /// process tier's only backend (nono) failures always land in
    /// `Keeper` (a missing/failing `nono wrap` invocation). The hardened
    /// tier's hard failures belong here instead: `hardened` requested on
    /// a host that cannot provide it (macOS, or Linux without a working
    /// `runsc`) is a `Backend` error, never a silent downgrade to
    /// `process`.
    Backend(String),
    Keeper(String),
    /// CLAUDE.md's error contract names `ssh` as its own layer; key
    /// generation/resolution failures (task 6.1) land here rather than
    /// `Keeper`, even though both currently surface through the same
    /// exit code (keeper/connection, 5) until task group 7 wires up a
    /// dedicated CLI.
    Ssh(String),
}

impl From<io::Error> for UpError {
    fn from(e: io::Error) -> Self {
        UpError::State(e)
    }
}

impl fmt::Display for UpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UpError::State(e) => write!(f, "state: {e}"),
            UpError::Policy(msg) | UpError::Config(msg) => write!(f, "config: {msg}"),
            UpError::Provider(e) => write!(f, "provider: {e}"),
            UpError::Backend(msg) => write!(f, "backend: {msg}"),
            UpError::Keeper(msg) => write!(f, "keeper: {msg}"),
            UpError::Ssh(msg) => write!(f, "ssh: {msg}"),
        }
    }
}

impl std::error::Error for UpError {}

pub fn up(
    manifest: &Manifest,
    project_root: &Path,
    opts: &UpOptions,
) -> Result<UpOutcome, UpError> {
    // `env.provider` is already validated and normalized by `config::parse`
    // (the only place a `Manifest` is constructed), so this only ever
    // dispatches to a real implementation. Selecting the provider is the
    // *whole* of what this function does that `up_with_provider` does not —
    // see that function's doc for why the split is drawn exactly here.
    let provider = ProviderKind::from_name(&manifest.env.provider).map_err(UpError::Provider)?;
    #[cfg(feature = "research-swift-provider")]
    advise_or_refuse_swift_without_apple_evidence(manifest, project_root)?;
    if manifest.env.provider == "flox"
        && let Some(warning) = crate::provider::flox::profile_warning(project_root)
    {
        eprintln!("devcroft: warning: {warning}");
    }
    up_with_provider(manifest, project_root, opts, &provider)
}

/// The swift provider's evidence scan, applied the way the manifest asks:
/// as one warning by default, as a refusal at layer `provider` when the
/// manifest sets `[env] require_native_apple_evidence = true`.
///
/// Here, in `up`, and not in the provider's `resolve`: the scan judges
/// whether swift is the *best* provider for this project, which is a
/// question about the manifest's choice, not about the environment —
/// and the manifest is what `up` holds and `resolve` does not. It used
/// to be a hard refusal inside `resolve`, and review made the case
/// against that (`provider::swift::apple_evidence_advice`'s doc): an
/// explicit `provider = "swift"` should be honoured as written, and a
/// heuristic should advise. The injection seam (`up_with_provider`)
/// bypasses this on purpose — a test row is not a manifest choice.
#[cfg(feature = "research-swift-provider")]
fn advise_or_refuse_swift_without_apple_evidence(
    manifest: &Manifest,
    project_root: &Path,
) -> Result<(), UpError> {
    if manifest.env.provider != "swift" {
        return Ok(());
    }
    let Some(advice) = crate::provider::swift::apple_evidence_advice(project_root) else {
        return Ok(());
    };
    if manifest.env.require_native_apple_evidence {
        return Err(UpError::Provider(
            crate::provider::ProviderError::CoveredByQualifiedProvider {
                provider: "swift",
                reason: format!(
                    "refused because this manifest sets `require_native_apple_evidence = true`: \
                     {advice}"
                ),
            },
        ));
    }
    eprintln!("devcroft: warning: swift: {advice}");
    Ok(())
}

/// `up`, with the provider supplied rather than selected from the manifest.
///
/// **This holds `up`'s entire body, not just the part after resolution**,
/// and that is the requirement rather than a convenience: the lifecycle
/// lock, the health/recreate decision, the deny-overlap validation, the
/// mount-isolation probe, listener-before-restriction ordering and hook
/// ordering all live in here. A seam drawn *after* those would let an
/// injected caller skip them and still call itself a test of `up`
/// (`provider-injection-seam`: "the injected path is the enforcement
/// path"). One function with two callers cannot drift; two functions that
/// must be kept in step can, and this project designs that class of bug out
/// rather than watching for it — the same reasoning that makes
/// `resolved_grants` and `to_capability_set` share one resolver.
///
/// **Reachable only through the `test-support` feature.** The function is
/// `pub` because a `pub(crate)` item cannot be re-exported, but its module
/// is crate-private, so in a default build there is no path to it from
/// outside — the ordinary facade pattern. `crate::test_support` re-exports
/// it, and that module does not exist unless the feature is on. The feature
/// carries this rather than `cfg(test)` because the integration suite
/// compiles this crate as an ordinary dependency, where `cfg(test)` is
/// false.
pub fn up_with_provider(
    manifest: &Manifest,
    project_root: &Path,
    opts: &UpOptions,
    provider: &dyn crate::provider::ProviderEntry,
) -> Result<UpOutcome, UpError> {
    // `remove-manifest-filesystem` D3: refuse a project root that equals,
    // contains, or lies inside a baseline-denied path before creating state or
    // touching the lifecycle lock directory.
    policy::check_project_root_against_baseline_denials(project_root)
        .map_err(|e| UpError::Config(e.to_string()))?;
    // `add-session-locale` D2: a locale the manifest names that the session
    // can't load is a configuration error, refused before any work.
    crate::locale::check_manifest(manifest).map_err(UpError::Config)?;
    let paths = StatePaths::new(&manifest.sandbox.name)?;
    let previous_meta = state::read_meta(&paths.meta)?;
    if let Some(meta) = &previous_meta
        && meta.project_root != project_root.to_string_lossy()
    {
        return Err(UpError::Config(format!(
            "sandbox '{name}' already exists for a different project root\n  \
             recorded: {recorded}\n   current: {current}\n\
             two worktrees of one repository share a committed `devcroft.toml`, \
             and so share a sandbox name; give this one its own with \
             `devcroft up --name <other>`",
            name = manifest.sandbox.name,
            recorded = meta.project_root,
            current = project_root.display(),
        )));
    }

    let effective_has_netns = crate::trust::default_has_own_netns();
    let is_healthy_reuse =
        !opts.recreate && matches!(state::health(&paths), Ok(Health::Healthy(_)));
    // On a healthy, non-recreate `up`, run read-only attach admission (D8)
    // BEFORE any invalidation can touch the approval record or prepare an agent.
    if is_healthy_reuse && let Some(meta) = &previous_meta {
        crate::trust::check_attach(&manifest.sandbox.name, project_root, meta)
            .map_err(UpError::Config)?;
    }

    // `add-manifest-approval` D1, D4, D5, D7, D11, D12:
    // Load the manifest on disk in a single O_NOFOLLOW/nlink==1 read and admit
    // it before any phase reads project input.
    let loaded_on_disk = crate::config::load_verified_at(project_root);
    let mut effective_manifest = match (is_healthy_reuse, previous_meta.as_ref(), loaded_on_disk) {
        (true, _, Ok(loaded)) => crate::trust::admit_read_only(&loaded, effective_has_netns)
            .map_err(|e| UpError::Config(format!("trust admission: {e}")))?,
        (true, Some(meta), Err(_))
            if meta.trust_state == Some(crate::trust::TrustState::Untrusted) =>
        {
            // Untrusted healthy generations stay attachable regardless of current bytes.
            let mut sanitized = manifest.clone();
            let not_applied =
                crate::trust::sanitize_untrusted_in_place(&mut sanitized, effective_has_netns);
            crate::trust::EffectiveManifest {
                manifest: sanitized,
                trust_state: crate::trust::TrustState::Untrusted,
                manifest_sha256: meta.manifest_sha256.clone().unwrap_or_default(),
                project_root: project_root
                    .canonicalize()
                    .unwrap_or_else(|_| project_root.to_path_buf()),
                approval_timestamp: None,
                not_applied,
                just_invalidated: false,
                approval_state: None,
            }
        }
        (_, _, Ok(loaded)) => crate::trust::admit_for_up(&loaded, effective_has_netns)
            .map_err(|e| UpError::Config(format!("trust admission: {e}")))?,
        (_, _, Err(crate::config::ConfigError::UnsafeManifest { path, reason })) => {
            return Err(UpError::Config(format!(
                "unsafe manifest {}: {reason}",
                path.display()
            )));
        }
        (_, _, Err(e)) => {
            return Err(UpError::Config(format!(
                "reading manifest for admission: {e}"
            )));
        }
    };
    // Preserve an explicit `--name <other>` sandbox name override while keeping
    // the admitted manifest's sanitized fields and exact on-disk SHA-256.
    effective_manifest.manifest.sandbox.name = manifest.sandbox.name.clone();
    let manifest = &effective_manifest.manifest;

    // D12: on an untrusted checkout (when starting/recreating), refuse providers
    // whose host-side phases evaluate repository code or fetch dynamic URLs.
    let git_protections: Vec<PathBuf> = if !is_healthy_reuse
        && effective_manifest.trust_state == crate::trust::TrustState::Untrusted
    {
        match provider.untrusted_checkout_policy() {
            crate::provider::UntrustedProviderPolicy::RefuseEvaluator => {
                return Err(UpError::Config(format!(
                    "untrusted checkout: provider `{}` evaluates repository definitions on the host; \
                     run `devcroft trust` to approve this manifest, or `devcroft up --file-only`",
                    provider.static_name()
                )));
            }
            crate::provider::UntrustedProviderPolicy::RefuseDynamicUrls => {
                return Err(UpError::Config(format!(
                    "untrusted checkout: provider `{}` downloads from repository-chosen URLs; \
                     run `devcroft trust` to approve this manifest, or `devcroft up --file-only`",
                    provider.static_name()
                )));
            }
            crate::provider::UntrustedProviderPolicy::RefuseUnqualified => {
                return Err(UpError::Config(format!(
                    "untrusted checkout: provider `{}` is not yet qualified for untrusted checkouts; \
                     run `devcroft trust` to approve this manifest",
                    provider.static_name()
                )));
            }
            crate::provider::UntrustedProviderPolicy::Allowed => {}
        }
        crate::trust::collect_untrusted_git_protections(&effective_manifest.project_root)
            .map_err(UpError::Config)?
            .into_iter()
            .map(|p| p.path)
            .collect()
    } else {
        Vec::new()
    };

    // D7: withhold user `[credentials] env` and `[[credentials.broker]]` from
    // untrusted checkouts; an explicitly selected agent recipe still keeps its own.
    let mut effective_opts = *opts;
    if !is_healthy_reuse && effective_manifest.trust_state == crate::trust::TrustState::Untrusted {
        if effective_manifest.just_invalidated {
            eprintln!(
                "devcroft: approval invalidated because devcroft.toml changed; \
                 starting untrusted (run `devcroft trust` to approve again)"
            );
        }
        for na in &effective_manifest.not_applied {
            eprintln!(
                "devcroft: untrusted manifest: did not apply {} ({}); run `devcroft trust` to approve",
                na.key, na.summary
            );
        }
        for name in opts.credentials {
            eprintln!(
                "devcroft: untrusted checkout: withheld user credential `{name}`; \
                 run `devcroft trust` to approve"
            );
        }
        for broker in opts.brokers {
            eprintln!(
                "devcroft: untrusted checkout: withheld user broker `{}` ({}); \
                 run `devcroft trust` to approve",
                broker.env, broker.host
            );
        }
        effective_opts.credentials = &[];
        effective_opts.brokers = &[];
    }
    let opts = &effective_opts;

    // Before acquiring the sandbox lifecycle lock (so a stalled or failing
    // download never holds `down`/`rm` and never tears down an existing healthy
    // keeper), resolve selection and prepare the agent object unless this is an
    // unchanged healthy `AlreadyUp`.
    let prepared_agent = match opts.agent {
        Some(agent_opts) => Some(prepare_agent_before_lock(
            manifest,
            project_root,
            opts,
            agent_opts,
            &paths,
            previous_meta.as_ref(),
        )?),
        None => None,
    };

    // Held for the whole of `up` — see `acquire_lifecycle_lock`'s doc for
    // the concurrent-`up` race this closes.
    let lock = state::acquire_lifecycle_lock(&paths.lifecycle_lock)?;
    // An artifact-store provider's object is referenced only by the `Meta`
    // this `up` writes; the shared lease keeps a concurrent sweep off it
    // until then (`add-mise-provider` M4, `add-pixi-provider` P3).
    let store_provider = crate::provider::artifacts::STORE_PROVIDERS
        .iter()
        .find(|p| **p == provider.static_name())
        .copied();
    let artifact_lease = store_provider
        .map(crate::provider::artifacts::lease)
        .transpose()
        .map_err(UpError::Provider)?;
    let runtime_lease =
        crate::provider::artifacts::lease(crate::provider::artifacts::RUNTIME_STORE)
            .map_err(UpError::Provider)?;
    let outcome = up_locked(
        manifest,
        &effective_manifest,
        &git_protections,
        project_root,
        opts,
        provider,
        &paths,
        prepared_agent.as_ref(),
    );
    // A recreation that failed after its teardown leaves the sandbox down,
    // with the previous `Meta` still recorded. Say so instead of implying
    // nothing changed; no rollback is claimed (`validate-before-recreate`).
    // A failure in the preflight leaves the keeper healthy and says nothing.
    if outcome.is_err()
        && opts.recreate
        && paths.meta.exists()
        && !matches!(state::health(&paths), Ok(Health::Healthy(_)))
    {
        eprintln!(
            "devcroft: sandbox '{}' is now down: the recreation failed after its keeper \
             was stopped; its previous state is still recorded; fix the error above and \
             run `devcroft up`",
            manifest.sandbox.name
        );
    }
    let sweep_default_agent_store =
        prepared_agent.is_some() && opts.agent.and_then(|a| a.store).is_none();
    drop(prepared_agent);
    drop(runtime_lease);
    drop(artifact_lease);
    if let Some(name) = store_provider {
        crate::provider::artifacts::sweep(name).map_err(UpError::Provider)?;
    }
    crate::provider::artifacts::sweep(crate::provider::artifacts::RUNTIME_STORE)
        .map_err(UpError::Provider)?;
    if sweep_default_agent_store {
        crate::provider::artifacts::sweep(crate::provider::artifacts::AGENT_STORE)
            .map_err(UpError::Provider)?;
    }
    // An `up` that failed before creating the sandbox's directory (a
    // provider resolution failure leaves it uncreated on purpose) has no
    // state for the lock to guard, and would otherwise leave
    // `<name>.lock` behind in the shared data dir for good.
    if !paths.root.exists() {
        lock.remove();
    }
    outcome
}

/// The startup checks that need only the manifest, the user configuration
/// and this shell (`validate-before-recreate`): run before anything is torn
/// down, resolved or created, so a missing credential leaves a working
/// sandbox running. Not run on the `AlreadyUp` path, which needs none of
/// them.
///
/// A requested credential the manifest also sets in `[env.vars]` is refused:
/// one is a committed literal, the other the user's secret, and which wins
/// is not something either reader should have to guess (the same rule
/// `config::parse` applies within one manifest).
fn map_agent_pkg_err(e: crate::agent_package::AgentPackageError) -> UpError {
    match e {
        crate::agent_package::AgentPackageError::Config(m) => UpError::Config(m),
        crate::agent_package::AgentPackageError::Provider(m) => {
            UpError::Provider(ProviderError::ResolutionFailed(m))
        }
        crate::agent_package::AgentPackageError::Backend(m) => UpError::Backend(m),
    }
}

struct PreparedAgent {
    next_state: state::AgentMetaState,
    materialized: Option<crate::agent_package::MaterializedAgent>,
    effective_brokers: Vec<crate::config::BrokerDecl>,
    resolved_broker_values: std::collections::BTreeMap<String, zeroize::Zeroizing<String>>,
    active_hosts: Vec<String>,
    runtime_env_to_strip: Vec<String>,
    user_strip_runtime_env: Vec<String>,
    removed_cred_vars: Vec<String>,
}

fn prepare_agent_before_lock(
    manifest: &Manifest,
    project_root: &Path,
    opts: &UpOptions,
    agent_opts: &UpAgentOptions,
    paths: &StatePaths,
    previous_meta: Option<&state::Meta>,
) -> Result<PreparedAgent, UpError> {
    let host_platform = match &agent_opts.materialize_opts.host {
        Some(h) => h.clone(),
        None => crate::agent_package::HostPlatform::current().map_err(map_agent_pkg_err)?,
    };
    let sel_outcome =
        crate::agent_package::resolve_selection(&crate::agent_package::SelectionContext {
            existing_meta: previous_meta,
            recreate: opts.recreate,
            flags: agent_opts.flags,
            user_agent: agent_opts.user_config.agent.as_ref(),
            catalog: agent_opts.catalog,
            platform: &host_platform.platform_id,
            cwd: agent_opts.cwd,
            project_root,
            sandbox_name: &manifest.sandbox.name,
            manifest_sandbox_name: agent_opts.manifest_sandbox_name,
        })
        .map_err(map_agent_pkg_err)?;

    if let Some(ref diff) = sel_outcome.upgrade_diff {
        println!("{}", diff.format_summary());
    }

    // An unchanged, already healthy sandbox avoids redundant materialization or
    // credential command execution on plain `up`.
    if !opts.recreate && matches!(state::health(paths), Ok(Health::Healthy(_))) {
        let active_hosts = match &sel_outcome.next_state {
            state::AgentMetaState::Selected(rec) => rec.resolved_recipe.hosts.clone(),
            _ => Vec::new(),
        };
        return Ok(PreparedAgent {
            next_state: sel_outcome.next_state,
            materialized: None,
            effective_brokers: opts.brokers.to_vec(),
            resolved_broker_values: Default::default(),
            active_hosts,
            runtime_env_to_strip: Vec::new(),
            user_strip_runtime_env: Vec::new(),
            removed_cred_vars: Vec::new(),
        });
    }

    let state::AgentMetaState::Selected(ref rec) = sel_outcome.next_state else {
        let mut effective_brokers = opts.brokers.to_vec();
        effective_brokers.shrink_to_fit();
        check_brokers_with_policy(
            &policy::compile(manifest),
            manifest,
            &effective_brokers,
            &Default::default(),
        )?;
        return Ok(PreparedAgent {
            next_state: sel_outcome.next_state,
            materialized: None,
            effective_brokers,
            resolved_broker_values: Default::default(),
            active_hosts: Vec::new(),
            runtime_env_to_strip: Vec::new(),
            user_strip_runtime_env: Vec::new(),
            removed_cred_vars: Vec::new(),
        });
    };

    let resolved_recipe = &rec.resolved_recipe;

    // Embedded recipes are gated by `agents/qualification-record.toml` (`add-agent-packages` 0.5):
    // refuse an unqualified or unmeasured `(recipe, version, platform, launch, auth_mode)` at
    // layer `config` before tearing down an existing keeper or downloading artifacts.
    if rec.source == crate::agent_package::recipe::RecipeSource::Embedded.display_label() {
        let record = crate::agent_qualification::QualificationRecord::embedded()
            .map_err(|e| UpError::Config(format!("reading qualification record: {e}")))?;
        record
            .check_qualified(
                &rec.recipe,
                &rec.resolved_version,
                &resolved_recipe.platform,
                crate::agent_qualification::LaunchPath::AgentRun,
                &rec.auth_mode,
            )
            .map_err(UpError::Config)?;
    }

    // Platform & manifest requirements checked before teardown & provider resolution.
    if resolved_recipe.requires.loopback_any
        && manifest.network.loopback != crate::config::NetworkLoopback::Any
    {
        return Err(UpError::Config(format!(
            "agent `{}` requires `network.loopback = \"any\"` in devcroft.toml",
            rec.recipe
        )));
    }
    #[cfg(target_os = "linux")]
    if resolved_recipe.requires.procfs {
        let exe = keeper_exe()?;
        if !matches!(crate::fleet::mount::probe_pid_namespace(&exe), Ok(true)) {
            return Err(UpError::Backend(format!(
                "agent `{}` requires private `procfs` (`procfs = true`), which this host cannot provide",
                rec.recipe
            )));
        }
    }
    for var in &resolved_recipe.reserved_env {
        if manifest.env.vars.contains_key(var) || manifest.env.forward.contains(var) {
            return Err(UpError::Config(format!(
                "`{var}` is in `reserved_env` for agent `{}` and cannot be set or forwarded by devcroft.toml",
                rec.recipe
            )));
        }
    }
    let user_strip: &[String] = agent_opts
        .user_config
        .agent
        .as_ref()
        .map(|a| a.strip_runtime_env.as_slice())
        .unwrap_or(&[]);
    let mut runtime_env_to_strip = Vec::new();
    for var in &resolved_recipe.requires.runtime_env {
        if manifest.env.vars.contains_key(var) || manifest.env.forward.contains(var) {
            if user_strip.contains(var) {
                println!(
                    "devcroft: stripped runtime_env variable `{var}` for agent `{}` (commands the agent starts will not see it either)",
                    rec.recipe
                );
                runtime_env_to_strip.push(var.clone());
            } else {
                return Err(UpError::Config(format!(
                    "project environment sets `{var}`, which conflicts with agent `{}` `requires.runtime_env`; add `{var}` to `[agent] strip_runtime_env` to strip it",
                    rec.recipe
                )));
            }
        }
    }

    // Check auth prerequisites, brokers, and recipe hosts against manifest + recipe hosts.
    let origin_name = policy::leak_origin_name(&rec.recipe);
    let pre_policy =
        policy::compile(manifest).with_agent_hosts(origin_name, &resolved_recipe.hosts);

    // Collect every credential & endpoint variable declared by any auth mode
    // on this recipe so collisions are refused across every mode.
    let mut recipe_cred_vars = std::collections::BTreeSet::new();
    if let Some(rb) = &resolved_recipe.auth.broker {
        recipe_cred_vars.insert(rb.env.clone());
        recipe_cred_vars.insert(rb.endpoint_env.clone());
    }
    if let Ok(loaded) = agent_opts
        .catalog
        .find(&rec.recipe, Some(&rec.resolved_version))
    {
        for mode_decl in loaded.auth.values() {
            if let Some(b) = &mode_decl.broker {
                recipe_cred_vars.insert(b.env.clone());
                recipe_cred_vars.insert(b.endpoint_env.clone());
            }
        }
    }
    for var_name in &recipe_cred_vars {
        if manifest.env.vars.contains_key(var_name)
            || manifest.env.forward.contains(var_name)
            || opts.credentials.contains(var_name)
        {
            return Err(UpError::Config(format!(
                "agent `{}` credential variable `{var_name}` conflicts with manifest `[env]` or user `[credentials] env`",
                rec.recipe
            )));
        }
    }

    let mut effective_brokers = opts.brokers.to_vec();
    let mut resolved_broker_values: std::collections::BTreeMap<String, zeroize::Zeroizing<String>> =
        Default::default();
    let removed_cred_vars: Vec<String> = recipe_cred_vars.iter().cloned().collect();

    let mut matched_identical = false;
    for ub in opts.brokers {
        let host_collides = resolved_recipe
            .hosts
            .iter()
            .any(|h| h.eq_ignore_ascii_case(&ub.host))
            || resolved_recipe
                .auth
                .broker
                .as_ref()
                .is_some_and(|rb| rb.host.eq_ignore_ascii_case(&ub.host));
        let var_collides =
            recipe_cred_vars.contains(&ub.env) || recipe_cred_vars.contains(&ub.endpoint_env);
        if host_collides || var_collides {
            if rec.auth_mode == "api-key"
                && let Some(rb) = &resolved_recipe.auth.broker
                && ub.host.eq_ignore_ascii_case(&rb.host)
                && ub.header == rb.header
                && ub.env == rb.env
                && ub.endpoint_env == rb.endpoint_env
                && ub.placeholder == rb.placeholder
            {
                println!(
                    "devcroft: user `[[credentials.broker]]` entry for `{}` matches agent `{}` and will be used once",
                    ub.host, rec.recipe
                );
                matched_identical = true;
            } else {
                let conflict_target = match &resolved_recipe.auth.broker {
                    Some(rb) => format!(
                        "{}, header={}, env={}, endpoint_env={}, placeholder={}",
                        rb.host,
                        rb.header,
                        rb.env,
                        rb.endpoint_env,
                        rb.placeholder.as_deref().unwrap_or("<none>")
                    ),
                    None => format!(
                        "auth_mode={}, hosts=[{}]",
                        rec.auth_mode,
                        resolved_recipe.hosts.join(", ")
                    ),
                };
                return Err(UpError::Config(format!(
                    "user `[[credentials.broker]]` ({}, header={}, env={}, endpoint_env={}, placeholder={}) conflicts with agent `{}` broker ({conflict_target})",
                    ub.host,
                    ub.header,
                    ub.env,
                    ub.endpoint_env,
                    ub.placeholder.as_deref().unwrap_or("<none>"),
                    rec.recipe,
                )));
            }
        }
    }

    if rec.auth_mode == "api-key" {
        if !pre_policy.network_block {
            return Err(UpError::Config(format!(
                "agent `{}` under auth mode `api-key` requires `network.default = \"deny\"` (pass `--no-agent` to opt out)",
                rec.recipe
            )));
        }
        if let Some(rb) = &resolved_recipe.auth.broker {
            if !matched_identical {
                effective_brokers.push(crate::config::BrokerDecl {
                    host: rb.host.clone(),
                    header: rb.header.clone(),
                    env: rb.env.clone(),
                    endpoint_env: rb.endpoint_env.clone(),
                    placeholder: rb.placeholder.clone(),
                });
            }

            let cred_opts = match agent_opts.credential_opts {
                Some(o) => o.clone(),
                None => crate::agent_package::CredentialCmdOptions::from_host(),
            };
            let host_val = std::env::var(&rb.env).ok();
            let secret = crate::agent_package::resolve_api_key_for_up(
                &rec.recipe,
                &rb.env,
                host_val,
                agent_opts.user_config,
                &cred_opts,
            )
            .map_err(map_agent_pkg_err)?;
            resolved_broker_values.insert(rb.env.clone(), secret);
        }
    }

    check_brokers_with_policy(
        &pre_policy,
        manifest,
        &effective_brokers,
        &resolved_broker_values,
    )?;

    // Check refused auth transition before download; only drop auth state after
    // materialization and executable-grant verification succeed so a failed
    // preparation never wipes the existing sandbox's auth state.
    if !agent_opts.flags.drop_auth_state
        && let Some(tr) = &sel_outcome.auth_transition
    {
        let sandbox_home =
            crate::services::artifact_dir(project_root, &manifest.sandbox.name).join("home");
        crate::agent_package::enforce_or_drop_auth_state(
            &sandbox_home,
            &tr.recipe,
            &tr.old_mode,
            &tr.new_mode,
            tr.old_state.as_ref(),
            false,
        )
        .map_err(map_agent_pkg_err)?;
    }

    // Materialize under object lock + store lease (before sandbox lifecycle lock),
    // then verify agent binary dependencies against the agent's own grants + baseline.
    let owned_default_store;
    let store = match agent_opts.store {
        Some(s) => s,
        None => {
            owned_default_store =
                crate::agent_package::AgentStore::open_default().map_err(map_agent_pkg_err)?;
            &owned_default_store
        }
    };
    let mat = store
        .materialize(resolved_recipe.clone(), &agent_opts.materialize_opts)
        .map_err(map_agent_pkg_err)?;
    crate::agent_package::verify_agent_executable_grants(&mat.content_dir, resolved_recipe)
        .map_err(map_agent_pkg_err)?;
    // A re-signed object must be the one its qualification row measured
    // (`add-agent-adhoc-resign` D5), checked before any teardown; `agent
    // run` makes the same check.
    crate::agent_package::check_qualified_object(rec, &mat.object_dir)
        .map_err(map_agent_pkg_err)?;
    if agent_opts.flags.drop_auth_state
        && let Some(tr) = &sel_outcome.auth_transition
    {
        let sandbox_home =
            crate::services::artifact_dir(project_root, &manifest.sandbox.name).join("home");
        crate::agent_package::enforce_or_drop_auth_state(
            &sandbox_home,
            &tr.recipe,
            &tr.old_mode,
            &tr.new_mode,
            tr.old_state.as_ref(),
            true,
        )
        .map_err(map_agent_pkg_err)?;
    }

    let active_hosts = resolved_recipe.hosts.clone();
    Ok(PreparedAgent {
        next_state: sel_outcome.next_state,
        materialized: Some(mat),
        effective_brokers,
        resolved_broker_values,
        active_hosts,
        runtime_env_to_strip,
        user_strip_runtime_env: user_strip.to_vec(),
        removed_cred_vars,
    })
}

/// The one line `up` prints for an agent whose object is re-signed
/// (`add-agent-adhoc-resign` D6): once the sandbox is up, from the recorded
/// recipe, so it also appears when it was already up and never on a failed
/// start.
fn print_resign_disclosure(p: &PreparedAgent) {
    if let state::AgentMetaState::Selected(ref rec) = p.next_state
        && let Some(line) = rec.resolved_recipe.resign_disclosure()
    {
        println!("devcroft: note: {line}");
    }
}

fn preflight(
    manifest: &Manifest,
    opts: &UpOptions,
    prepared: Option<&PreparedAgent>,
) -> Result<(), UpError> {
    for name in opts.credentials {
        if manifest.env.vars.contains_key(name) {
            return Err(UpError::Config(format!(
                "`{name}` is requested by your `[credentials] env` and also set by this \
                 project's `[env.vars]`; one is your secret and the other a committed value \
                 — remove it from whichever you did not mean"
            )));
        }
        if std::env::var_os(name).is_none() {
            return Err(UpError::Config(format!(
                "`{name}` is requested by your `[credentials] env` but is not set in this \
                 shell; set it, or remove it from your user configuration"
            )));
        }
    }
    match prepared {
        Some(p) => {
            let compiled = if let state::AgentMetaState::Selected(ref rec) = p.next_state {
                policy::compile(manifest)
                    .with_agent_hosts(policy::leak_origin_name(&rec.recipe), &p.active_hosts)
            } else {
                policy::compile(manifest)
            };
            check_brokers_with_policy(
                &compiled,
                manifest,
                &p.effective_brokers,
                &p.resolved_broker_values,
            )
        }
        None => check_brokers(manifest, opts.brokers),
    }
}

/// The `bash` for an agent whose recipe declares `requires.shell_env`, or a
/// refusal when the environment has none (`add-agent-bash-shell` D4): the
/// agent would start and fail at its first command. devcroft's own shell isn't
/// offered, because it reports a failed background job as a success (D3).
fn agent_bash(
    agent: &state::AgentMetaState,
    resolution: &crate::provider::Resolution,
    session_shell: &crate::shell::ResolvedShell,
) -> Result<Option<String>, UpError> {
    let state::AgentMetaState::Selected(rec) = agent else {
        return Ok(None);
    };
    if rec.resolved_recipe.requires.shell_env.is_empty() {
        return Ok(None);
    }
    match crate::shell::resolve_bash(&resolution.env, &resolution.read_only_grants, session_shell) {
        Some(bash) => Ok(Some(bash.to_string_lossy().into_owned())),
        None => Err(UpError::Provider(ProviderError::ResolutionFailed(format!(
            "agent `{}` needs `bash`, and this project's environment has none; add `bash` to it \
             (pixi: `pixi add bash`), or pass `--no-agent`",
            rec.recipe
        )))),
    }
}

/// `up_with_provider`'s body, run with the lifecycle lock held.
#[allow(clippy::too_many_arguments)]
fn up_locked(
    manifest: &Manifest,
    effective: &crate::trust::EffectiveManifest,
    git_protections: &[PathBuf],
    project_root: &Path,
    opts: &UpOptions,
    provider: &dyn crate::provider::ProviderEntry,
    paths: &StatePaths,
    prepared: Option<&PreparedAgent>,
) -> Result<UpOutcome, UpError> {
    // `add-own-userland` D2: the project's pin is checked before anything
    // else, since a mismatch means this binary carries a different runtime
    // than the one the project was written against.
    match manifest.runtime.generation {
        Some(pinned) if pinned != crate::runtime::GENERATION => {
            return Err(UpError::Config(format!(
                "this project pins runtime generation {pinned} (`[runtime] generation = \
                 {pinned}` in devcroft.toml), but this devcroft embeds generation {}; \
                 install a devcroft whose runtime is generation {pinned}, or pin \
                 generation {} after checking what it changes (docs/base-runtime.md)",
                crate::runtime::GENERATION,
                crate::runtime::GENERATION
            )));
        }
        Some(_) => {}
        None => eprintln!(
            "devcroft: runtime generation {g} (this project does not pin one; add \
             `[runtime]` with `generation = {g}` to devcroft.toml to pin it)",
            g = crate::runtime::GENERATION
        ),
    }
    let initial_grants = policy::compile(manifest)
        .to_capability_plan()
        .resolved_grants(project_root)
        .map_err(|e| UpError::Config(e.to_string()))?;
    if let Some((grant, store)) = policy::artifact_store_write_overlap(&initial_grants) {
        return Err(UpError::Config(format!(
            "filesystem write grant {} overlaps shared provider store {}; remove the write grant",
            grant.display(),
            store.display()
        )));
    }
    // **A state directory belongs to the project root it was created for.**
    //
    // `meta.json` has always recorded `project_root`; nothing ever compared
    // it, so two git worktrees of one repo — which share a committed
    // `devcroft.toml`, and therefore a sandbox *name* — silently shared one
    // sandbox. The second `up` adopted the first's keeper, and an agent
    // working in worktree B ran against worktree A's environment and grants.
    // Detection of an existing bug rather than new bookkeeping
    // (`add-agent-workload` task group 1).
    //
    // **Before the health decision below, and that placement is the fix.**
    // The first version of this sat after it and never fired for the case it
    // exists to catch: a *healthy* sandbox returns `AlreadyUp` early, and
    // adopting a healthy sandbox from the wrong root is precisely the silent
    // failure. Caught by the worktree test, not by review. "Does this state
    // dir belong to me" has to be answered before "should I adopt it".
    // Read once, before anything rewrites it: besides the project-root
    // check below, it carries the one per-sandbox fact `up` cannot
    // re-derive, its port allocations.
    let previous_meta = state::read_meta(&paths.meta)?;
    if let Some(meta) = &previous_meta
        && meta.project_root != project_root.to_string_lossy()
    {
        return Err(UpError::Config(format!(
            "sandbox '{name}' already exists for a different project root\n  \
             recorded: {recorded}\n   current: {current}\n\
             two worktrees of one repository share a committed `devcroft.toml`, \
             and so share a sandbox name; give this one its own with \
             `devcroft up --name <other>`",
            name = manifest.sandbox.name,
            recorded = meta.project_root,
            current = project_root.display(),
        )));
    }

    // `allow-loopback-ephemeral-ports`: refused here, before the health
    // decision can tear anything down and before any state is written,
    // wherever the sandbox would not have a loopback of its own.
    refuse_loopback_any_without_own_namespace(manifest, || {
        keeper_exe().is_ok_and(|exe| matches!(crate::fleet::netns::probe(&exe), Ok(true)))
    })?;

    let previous_local_temp = previous_meta
        .as_ref()
        .is_some_and(|meta| meta.local_temp.is_some());
    let outcome = if opts.recreate {
        // Before anything stops: a check that fails here leaves the running
        // keeper, proxy and sessions as they were (`validate-before-recreate`).
        preflight(manifest, opts, prepared)?;
        // `terminate_and_wait` reads and identity-verifies each pidfile
        // itself (`is_same_process` — a resurrected unrelated process
        // must never be signaled on the strength of a bare pid number
        // read back off disk), and no-ops cleanly if either is absent or
        // stale, so no separate `health()` check or liveness guard is
        // needed here first.
        state::terminate_and_wait(&paths.pidfile, TERMINATE_GRACE_PERIOD);
        // The egress proxy is a separate process from the keeper (see
        // `crate::proxy`'s module doc for why it must be), so tearing
        // down the keeper above says nothing about it. `--recreate`
        // means "redo everything from the manifest", and the manifest's
        // `network.allow` may have changed — an old proxy is running
        // with whatever allowlist it was spawned with baked into its own
        // env, so reusing it here would silently ignore that change
        // until the next full `down`.
        state::terminate_and_wait(&paths.proxy_pidfile, TERMINATE_GRACE_PERIOD);
        super::stray::stop(&paths.root, TERMINATE_GRACE_PERIOD);
        state::clear_runtime_state(paths)?;
        // A recreated sandbox does not start out needing attention
        // (`agent-attention`): what the last one's agent said was about
        // that sandbox. `down` keeps it, as it keeps everything else; `rm`
        // takes it with the artifact directory.
        crate::fleet::report::clear(&crate::fleet::report::path(
            project_root,
            &manifest.sandbox.name,
        ))
        .map_err(UpError::State)?;
        UpOutcome::Recreated
    } else {
        match state::health(paths)? {
            Health::Healthy(_) => {
                if let Some(p) = prepared
                    && let state::AgentMetaState::Selected(ref rec) = p.next_state
                    && !p.active_hosts.is_empty()
                {
                    println!(
                        "devcroft: agent `{}` egress host(s): {}",
                        rec.recipe,
                        p.active_hosts.join(", ")
                    );
                }
                if let Some(p) = prepared {
                    print_resign_disclosure(p);
                }
                return Ok(UpOutcome::AlreadyUp);
            }
            Health::Stale(_) => {
                preflight(manifest, opts, prepared)?;
                // The proxy outlives a crashed keeper — it is a separate
                // process with its own pidfile — and `clear_runtime_state`
                // only *forgets* it (its own comment says the kill happens
                // before it runs, which was true for `down` and `--recreate`
                // and not here). Forgetting a live proxy meant the next
                // `ensure_egress_proxy` spawned a second one, leaving the
                // first listening with the previous allowlist and token,
                // owned by nobody. Found by spec review, not by a test —
                // `tests/egress_proxy_e2e.rs` now has the one that would
                // have.
                state::terminate_and_wait(&paths.proxy_pidfile, TERMINATE_GRACE_PERIOD);
                // What the dead keeper's sessions left running outside it.
                super::stray::stop(&paths.root, TERMINATE_GRACE_PERIOD);
                state::clear_runtime_state(paths)?;
                UpOutcome::Recovered
            }
            Health::None => {
                preflight(manifest, opts, prepared)?;
                UpOutcome::Started
            }
        }
    };

    // Resolved before anything else touches the host: `hardened` on a
    // host that cannot provide it must fail before state-dir creation or
    // provider resolution do any work, never as a silent downgrade to
    // `process` (CLAUDE.md's error contract; add-hardened-tier's
    // "Tier resolution fails loudly" design decision).

    // Host-side, before any restriction applies (design.md decision 2):
    // the resolved environment and its store grants are captured now,
    // once, and folded into the profile/bundle the sandbox will be
    // confined to. This step is identical for both tiers — the two-phase
    // execution model (CLAUDE.md) is backend-generic, not just
    // process-tier.
    let local_temp = (cfg!(target_os = "macos") && provider.native().is_none())
        .then(|| crate::runtime::local_temp::path(&paths.root));
    if local_temp.is_some() && !previous_local_temp {
        eprintln!(
            "devcroft: macOS uses private temp by default; the host's /tmp is not shared and TMPDIR is this sandbox's own"
        );
    }
    let home = crate::services::artifact_dir(project_root, &manifest.sandbox.name).join("home");
    // This run's log starts here: a confined installer (mise, pixi) writes
    // to it first, then the provisioning process, then the keeper appends.
    // Nothing runs for this sandbox yet: a healthy one returned above, and
    // `--recreate` has stopped the old keeper. The state directory itself
    // is created only when something is written into it (below, or by the
    // installer), so a provider failure leaves none behind.
    if paths.root.is_dir() {
        std::fs::File::create(&paths.log)?;
    }
    let exe = keeper_exe()?;
    let mut resolution = provider
        .resolve_for_effective_up(
            project_root,
            opts.skip_hooks,
            local_temp.as_deref().map(|temp| (temp, home.as_path())),
            &crate::provider::Materialization {
                sandbox: &manifest.sandbox.name,
                policy: &policy::compile_effective(effective),
                state: &paths.root,
                project_root,
                log: &paths.log,
                exe: &exe,
                brokers: opts.brokers,
            },
            manifest,
        )
        .map_err(UpError::Provider)?;
    let macos_sdk_grant = provider
        .macos_sdk_grant_effective(project_root, manifest.env.pixi.as_ref())
        .map_err(UpError::Provider)?;
    let brew_prefix = brew_prefix_for(
        project_root,
        &manifest.sandbox.name,
        matches!(outcome, UpOutcome::Recreated),
    )?;

    // Check `requires.runtime_env` against variables exported by the project's
    // provider (`resolution.env`), refusing unless the user listed them in
    // `[agent] strip_runtime_env` so `agent run` can strip them on spawn
    // without removing them from `devcroft exec` / `shell`.
    let mut agent_stripped_runtime_env = Vec::new();
    if let Some(p) = prepared
        && let state::AgentMetaState::Selected(ref rec) = p.next_state
    {
        for var in &rec.resolved_recipe.requires.runtime_env {
            let authorized = p.user_strip_runtime_env.contains(var);
            if resolution.env.contains_key(var) && !p.runtime_env_to_strip.contains(var) {
                if authorized {
                    println!(
                        "devcroft: stripped runtime_env variable `{var}` for agent `{}` (commands the agent starts will not see it either)",
                        rec.recipe
                    );
                } else {
                    return Err(UpError::Config(format!(
                        "provider environment sets `{var}`, which conflicts with agent `{}` `requires.runtime_env`; add `{var}` to `[agent] strip_runtime_env` to strip it",
                        rec.recipe
                    )));
                }
            }
            if authorized && !agent_stripped_runtime_env.contains(var) {
                agent_stripped_runtime_env.push(var.clone());
            }
        }
    }

    // devcroft's own shell dependency, resolved host-side out of the
    // closure that was just materialized — see `crate::shell`. Resolved
    // here rather than inside `up_process` so the answer is recorded in
    // `Meta` with everything else the client side needs later, and so a
    // sandbox that has no shell at all fails before any state that
    // implies a working one is written.
    //
    // Through the common runtime layer (`add-own-userland` 3.3): the
    // environment's own shell when it has one, otherwise the runtime's.
    let shell_choice = crate::runtime::layer::resolve_shell(
        &resolution.env,
        &resolution.read_only_grants,
        &crate::services::artifact_dir(project_root, &manifest.sandbox.name),
    );
    // The agent this `up` records: the one just prepared, else the previous
    // record's, which `Meta` carries forward below.
    let agent_state = match prepared {
        Some(p) => p.next_state.clone(),
        None => previous_meta
            .as_ref()
            .map(|m| m.agent_state.clone())
            .unwrap_or_default(),
    };
    let agent_shell = agent_bash(&agent_state, &resolution, &shell_choice.shell)?;

    // `network.services` names services the environment must declare, and
    // is checked here, before any state exists, so a typo fails as a typo
    // rather than as a service that never started. `expose` needs a host
    // relay only fleet has so far (`add-port-allocation` P-NEW is where
    // `up` gets one), so it is refused rather than ignored.
    crate::services::check_declared_ports(
        &manifest.network.services,
        resolution.services.declared(),
    )
    .map_err(UpError::Config)?;
    if let Some((name, _)) = manifest.network.services.iter().find(|(_, s)| s.expose) {
        return Err(UpError::Config(format!(
            "network.services.{name}.expose: host mapping is implemented for fleet \
             agents (`devcroft fleet up`), not yet for `devcroft up`; reach the \
             service with `{}` meanwhile",
            ssh_tunnel_hint(&manifest.sandbox.name)
        )));
    }

    // Recorded now so `status` (task 4.3) can later tell whether the
    // environment has drifted since this `up`, and which concrete
    // backend it resolved to, without needing the manifest or project
    // root passed back in — the keeper itself is never told its own
    // state dir, so it can't answer either.
    let env_fingerprint = provider
        .fingerprint(project_root)
        .map_err(UpError::Provider)?;

    // The user's tooling layer, host-side in the same trusted phase and
    // before any state exists, so a layer that cannot be used fails `up` the
    // way the project's environment would. Only its `PATH` entries and its
    // store grant are kept (`crate::tooling`).
    let tools = match opts.tools {
        Some(layer) => {
            let resolved = crate::tooling::resolve(layer).map_err(UpError::Provider)?;
            let project_path = resolution
                .env
                .get("PATH")
                .filter(|_| !resolution.unset.iter().any(|k| k == "PATH"))
                .map(String::as_str);
            let record = state::ToolsRecord {
                path: layer.path.to_string_lossy().into_owned(),
                provider: layer.provider.static_name().to_string(),
                source: layer.source.as_str().to_string(),
                fingerprint: resolved.fingerprint.clone(),
                grants: resolved.grants.clone(),
                shadowed: crate::tooling::shadowed(project_path, &resolved.path_entries),
                path_entries: resolved.path_entries,
            };
            Some((layer.provider.static_name(), record))
        }
        None => None,
    };

    // ssh spec: "0700 state dir" — set on creation (mode only applies to
    // dirs `create_dir_all`/`DirBuilder` actually create, so an
    // already-existing root from before this existed is left alone, same
    // as `create_dir_all`'s own idempotency).
    //
    // Created here, immediately before the first write into it, rather
    // than at the top of `up`: it used to be created before provider
    // resolution, so every `up` that failed at layer `provider` — a
    // missing `.flox/`, an unlocked flake, a devbox project needing
    // `devbox install` — left an empty state directory behind for a
    // sandbox that never existed. Found by adversarial review, by
    // noticing this repo's own state dir had accumulated 23 of them from
    // test runs. Failures *after* this point still leave a directory,
    // and should: by then it holds real state, and `rm` is the cleanup.
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&paths.root)?;

    // The egress proxy is a separate, permanently unsandboxed process
    // (see `crate::proxy`'s module doc), spawned host-side here rather
    // than inside `up_process` so its port is known in time to be
    // recorded in `Meta` alongside everything else `status` needs and
    // the keeper can't answer. `policy::compile` alone (no keeper-exe or
    // provider-grant folding — neither affects the network fields) is
    // enough to know whether one is wanted at all.
    // Port and token always travel together — a proxy without a
    // recorded token would be indistinguishable from one predating
    // authentication entirely, so the pair is one `Option`, not two, all
    // the way to where each half is consumed.
    //
    // Spawned below, after the trust store: a brokered route verifies its
    // upstream against the bundle the sandbox's environment names.

    if shell_choice.runtime {
        eprintln!(
            "devcroft: {}",
            crate::runtime::layer::runtime_shell_notice()
        );
    }
    // `embed-brush-runtime` 2.6: said by the first `up` after the change.
    let removed = state::read_meta(&paths.meta)?
        .map(|m| m.host_shell_grants)
        .unwrap_or_default();
    if !removed.is_empty() {
        eprintln!(
            "devcroft: this sandbox no longer gets the host's shell: {} is not granted any more",
            removed.join(", ")
        );
    }
    let shell = &shell_choice.shell;

    // The provider's own grants plus the store path the resolved shell
    // lives in, folded together *here* rather than at compile time so
    // `Meta` and the compiled profile cannot disagree: `policy --render`
    // renders from `Meta`, and a rule reaching the backend that
    // `--render` cannot show is exactly what the policy capability
    // forbids. (The shell grant is redundant while `/nix/store` is
    // granted wholesale; `add-mount-isolation` is what makes it load-
    // bearing, and a grant that appears only then would appear
    // unexplained.)
    let mut provider_grants = resolution.read_only_grants.clone();
    if let Some(grant) = &shell.grant
        && !provider_grants.contains(grant)
    {
        provider_grants.push(grant.clone());
    }
    // The CA bundle the environment names, where the view would not have it
    // (`crate::trust_store`): granted with its own origin, and the variable
    // pointed at the path the grant is mounted at. Before `Meta`, which
    // records it, and before anything reads the environment.
    let artifact_dir = crate::services::artifact_dir(project_root, &manifest.sandbox.name);
    let trust_store = crate::trust_store::resolve(&resolution.env, &provider_grants, &artifact_dir);
    for line in &trust_store.refused {
        eprintln!("devcroft: warning: {line}");
    }
    trust_store.rewrite(&mut resolution.env);

    let effective_brokers: &[crate::config::BrokerDecl] = prepared
        .map(|p| p.effective_brokers.as_slice())
        .unwrap_or(opts.brokers);
    let brew_hosts = brew_hosts_for(manifest, brew_prefix.as_deref());
    let mut effective_allow = manifest.network.allow.clone();
    for h in &brew_hosts {
        if !effective_allow.iter().any(|a| a.eq_ignore_ascii_case(h)) {
            effective_allow.push(h.clone());
        }
    }
    if let Some(p) = prepared {
        for h in &p.active_hosts {
            if !effective_allow.iter().any(|a| a.eq_ignore_ascii_case(h)) {
                effective_allow.push(h.clone());
            }
        }
    }
    let pre_proxy_policy = match prepared.map(|p| &p.next_state) {
        Some(state::AgentMetaState::Selected(rec)) => policy::compile(manifest).with_agent_hosts(
            policy::leak_origin_name(&rec.recipe),
            &rec.resolved_recipe.hosts,
        ),
        _ => policy::compile(manifest),
    }
    .with_brew_hosts(&brew_hosts);
    let proxy = if pre_proxy_policy.wants_egress_proxy() {
        // The bundle as the host sees it: `rewrite` points the variable at
        // a canonical host path, and the proxy runs on the host.
        let tls_ca = resolution
            .env
            .get("SSL_CERT_FILE")
            .filter(|p| Path::new(p).is_file())
            .cloned();
        let empty_vals = Default::default();
        let broker_vals = prepared
            .map(|p| &p.resolved_broker_values)
            .unwrap_or(&empty_vals);
        Some(ensure_egress_proxy(
            paths,
            &effective_allow,
            effective_brokers,
            broker_vals,
            tls_ca,
        )?)
    } else {
        // A manifest that no longer wants filtering (`network.allow` was
        // emptied, or `network.default` changed to `"allow"`) leaves a
        // proxy from a previous `up` running with nothing left to filter
        // for — same "no orphan" reasoning `clear_runtime_state` already
        // applies to the keeper's own pidfile. (A broker cannot reach
        // here: `check_brokers` refused it without an allowlist.)
        stop_orphaned_egress_proxy(paths)?;
        None
    };

    if let Some(p) = prepared {
        if let state::AgentMetaState::Selected(ref rec) = p.next_state
            && !p.active_hosts.is_empty()
        {
            println!(
                "devcroft: agent `{}` added egress host(s): {}",
                rec.recipe,
                p.active_hosts.join(", ")
            );
        }
        let active_recipe = match &p.next_state {
            state::AgentMetaState::Selected(rec) => Some(rec.recipe.as_str()),
            _ => None,
        };
        let prev_mode1 = previous_meta
            .as_ref()
            .map(|m| m.mode1_recipes.clone())
            .unwrap_or_default();
        let next_mode1 = crate::agent_package::update_mode1_recipes(&prev_mode1, &p.next_state);
        let retained =
            crate::agent_package::retained_mode1_state_paths(&next_mode1, active_recipe, &home);
        if let Some(line) = crate::agent_package::format_retained_state_line(&retained) {
            println!("{line}");
        }
    }

    let post_create_pending = previous_meta
        .as_ref()
        .is_some_and(|m| m.post_create_pending);
    let exe = keeper_exe()?;
    let existing_runtime = if !opts.recreate {
        previous_meta
            .as_ref()
            .filter(|m| m.runtime_generation == Some(crate::runtime::GENERATION))
            .and_then(|m| m.runtime_object_id.as_deref())
            .map(crate::runtime::load_existing_object)
            .transpose()
            .map_err(UpError::Provider)?
            .flatten()
    } else {
        None
    };
    let runtime_plan = match existing_runtime {
        Some(plan) => plan,
        None => crate::runtime::materialize_object(&exe).map_err(UpError::Provider)?,
    };
    state::write_meta(
        &paths.meta,
        &state::Meta {
            mise_object_id: crate::provider::artifacts::object_id("mise", &provider_grants),
            pixi_object_id: crate::provider::artifacts::object_id("pixi", &provider_grants),
            project_root: project_root.to_string_lossy().into_owned(),
            provider: Some(manifest.env.provider.clone()),
            network_isolated: None,
            declared_ports: manifest.network.ports.clone(),
            service_port_bindings: Vec::new(),
            env_fingerprint,
            read_only_grants: provider_grants.clone(),
            resolved_backend: RESOLVED_BACKEND.to_string(),
            // What the provider declared, recorded so `status` can
            // report a service the supervisor never accepted — see
            // `Meta::declared_services`.
            declared_services: resolution
                .services
                .declared()
                .iter()
                .map(|s| s.name.clone())
                .collect(),
            ran_activation_hook: resolution.ran_activation_hook,
            activation_provisioned: false,
            // Carried forward: only a responsive keeper clears it.
            post_create_pending,
            // Decided by `up_process`, which records it.
            identity: None,
            sandbox_identity: None,
            shell: Some(shell.path.to_string_lossy().into_owned()),
            trust_store: trust_store.grants.clone(),
            // Decided by `up_process`, which records it.
            own_procfs: false,
            proxy_port: proxy.as_ref().map(|(port, _)| *port),
            proxy_token: proxy.as_ref().map(|(_, token)| token.clone()),
            // Carried forward when `agent` options are absent; explicit opt-out clears it.
            agent_object_id: match prepared {
                Some(p) => match &p.next_state {
                    state::AgentMetaState::Selected(rec) => Some(rec.object_id.clone()),
                    _ => None,
                },
                None => previous_meta
                    .as_ref()
                    .and_then(|m| m.agent_object_id.clone()),
            },
            agent_state,
            mode1_recipes: {
                let prev = previous_meta
                    .as_ref()
                    .map(|m| m.mode1_recipes.clone())
                    .unwrap_or_default();
                match prepared {
                    Some(p) => crate::agent_package::update_mode1_recipes(&prev, &p.next_state),
                    None => prev,
                }
            },
            keeper_protocol_version: state::KEEPER_PROTOCOL_VERSION,
            agent_stripped_runtime_env,
            agent_shell: agent_shell.clone(),
            allocations: previous_meta.map(|m| m.allocations).unwrap_or_default(),
            // Recomputed by `up_process` once isolation is decided.
            service_ports: Vec::new(),
            policy_digest: None,
            tools: tools.as_ref().map(|(_, record)| record.clone()),
            credentials: opts.credentials.to_vec(),
            brokers: effective_brokers.to_vec(),
            // Computed by `up_process` once the view is decided.
            base_runtime: None,
            runtime_generation: Some(crate::runtime::GENERATION),
            runtime_object_id: Some(runtime_plan.object_id.clone()),
            runtime_host_libraries: runtime_plan.host_libraries.clone(),
            local_temp: local_temp
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            macos_sdk_grant: macos_sdk_grant.clone(),
            brew_prefix: brew_prefix.clone(),
            brew_hosts: brew_hosts.clone(),
            host_shell_grants: Vec::new(),
            // Resolved by `up_process`, which records it.
            session_locale: None,
            trust_state: Some(effective.trust_state),
            manifest_sha256: Some(effective.manifest_sha256.clone()),
            approval_timestamp: effective.approval_timestamp,
            not_applied: effective.not_applied.clone(),
            manifest_visibility: Some(if cfg!(target_os = "linux") {
                "masked (name listed, unreadable)".to_string()
            } else {
                "denied (name listed, unreadable)".to_string()
            }),
        },
    )?;

    let outcome = up_process(
        provider,
        manifest,
        effective,
        git_protections,
        project_root,
        paths,
        opts,
        outcome,
        &resolution,
        &shell_choice,
        &provider_grants,
        &trust_store.grants,
        proxy,
        tools.as_ref().map(|(origin, record)| (*origin, record)),
        macos_sdk_grant.as_deref(),
        brew_prefix.as_deref(),
        &brew_hosts,
        &exe,
        &runtime_plan,
        prepared,
        agent_shell.as_deref(),
    )?;
    if let Some(p) = prepared {
        print_resign_disclosure(p);
    }
    Ok(outcome)
}

/// The sandbox's Homebrew prefix (`crate::brew_prefix`): only in a build
/// with the research-only `research-brew` feature, and only on macOS.
/// Without `/opt/zb`, one warning and no grant; any other refusal fails
/// `up` at layer `config`, naming the path.
///
/// `recreate` empties the prefix (keeping its owner file), after the old
/// keeper has stopped and before the new one starts: the layer is per
/// generation and isn't restored (`add-brew-package-layer` D1). `down` then
/// `up` keeps it.
fn brew_prefix_for(
    project_root: &Path,
    sandbox: &str,
    recreate: bool,
) -> Result<Option<String>, UpError> {
    if !(cfg!(feature = "research-brew") && cfg!(target_os = "macos")) {
        return Ok(None);
    }
    brew_prefix_at(
        Path::new(crate::brew_prefix::ROOT),
        project_root,
        sandbox,
        recreate,
    )
}

/// brew's hosts for this sandbox (`add-brew-package-layer` D8): all of
/// [`crate::brew_prefix::HOSTS`] when it has a prefix, the manifest denies by
/// default, and `[network] brew` isn't `false`; otherwise none. With
/// `network.default = "allow"` every host is reachable already.
fn brew_hosts_for(manifest: &Manifest, brew_prefix: Option<&str>) -> Vec<String> {
    let deny = matches!(
        manifest.network.default,
        crate::config::NetworkDefault::Deny
    );
    if brew_prefix.is_some() && manifest.network.brew && deny {
        crate::brew_prefix::HOSTS
            .iter()
            .map(|h| (*h).to_owned())
            .collect()
    } else {
        Vec::new()
    }
}

/// [`brew_prefix_for`] under any parent directory, for tests.
fn brew_prefix_at(
    root: &Path,
    project_root: &Path,
    sandbox: &str,
    recreate: bool,
) -> Result<Option<String>, UpError> {
    use crate::brew_prefix::{PrefixError, prepare, wipe};
    match prepare(root, project_root, sandbox) {
        Ok(path) => {
            if recreate {
                wipe(&path).map_err(|e| {
                    UpError::Config(format!("brew prefix: emptying {}: {e}", path.display()))
                })?;
            }
            Ok(Some(path.to_string_lossy().into_owned()))
        }
        Err(PrefixError::RootMissing) => {
            let root = root.display();
            eprintln!(
                "devcroft: warning: brew prefix unavailable: {root} does not exist \
                 (fallback: no prefix is granted; create it once with \
                 `sudo mkdir {root} && sudo chown $USER {root}`)"
            );
            Ok(None)
        }
        Err(PrefixError::Refused(why)) => Err(UpError::Config(format!("brew prefix: {why}"))),
    }
}

/// The "network isolation is degraded" warning, emitted only when this
/// sandbox actually loses something by not getting a namespace.
///
/// **It used to fire for every deny-network sandbox on macOS, which is
/// every macOS sandbox**, and its text described a port collision the
/// sandbox often could not have. A desktop application declares no
/// services and no ports; telling its author that "another sandbox
/// binding the same port will collide" is noise, and this file's own
/// `warn_if_activation_hook_ran` already states the rule it broke — a
/// warning that always fires is one people stop reading.
///
/// Isolation is requested for every deny-network sandbox
/// (`wants_network_isolation` returns `network_block`), and deliberately
/// so: **Landlock's network rules are TCP-only**, so on Linux a namespace
/// is the only thing closing UDP. That is a real loss when it is
/// unavailable, and it is worth a warning even with no ports declared.
///
/// **On macOS it is not a loss, measured.** Seatbelt's outbound deny
/// covers UDP: a full DNS round-trip to 8.8.8.8 from inside a sandbox
/// with `network.default = "deny"` fails with `Operation not permitted`,
/// while the same probe on the host returns 61 bytes. So a macOS sandbox
/// with no ports and no services loses nothing at all by having no
/// namespace, and has nothing to be warned about.
///
/// What remains platform-independent is the port table: if the manifest
/// declares ports or services, sharing the host's table is a real
/// consequence anywhere, and that is what the message now says.
fn warn_network_isolation_degraded(compiled: &crate::policy::CompiledPolicy, has_services: bool) {
    let shares_ports = has_services || !compiled.network_ports.is_empty();
    if shares_ports {
        eprintln!(
            "devcroft: warning: network isolation is degraded on this host: \
             unprivileged network namespaces are unavailable (fallback: this \
             sandbox's ports share the host's port table, and another sandbox \
             binding the same port will collide)"
        );
        return;
    }
    // No ports and no services: the only thing the namespace was buying
    // is the UDP closure, which matters only where the backend does not
    // already cover it.
    if !cfg!(target_os = "macos") {
        eprintln!(
            "devcroft: warning: network isolation is degraded on this host: \
             unprivileged network namespaces are unavailable (fallback: this \
             sandbox's `network.default = \"deny\"` is enforced for TCP but not \
             for UDP, which Landlock does not mediate)"
        );
    }
}

/// Starts the egress proxy if none from a previous `up` is still alive,
/// or reuses the live one's already-recorded port and token. Reuse only
/// ever applies across a `Health::Stale` recovery — `--recreate` already
/// tears the old proxy down before this runs (see the top of [`up`]), so
/// a live pidfile here can only mean "the keeper died independently of
/// the proxy," never "the manifest changed and this is stale." A proxy
/// found alive but with no recorded token (only possible from a
/// `meta.json` written before authentication existed) is **not**
/// eligible for reuse — it predates a token entirely, so there is
/// nothing correct to authenticate against, and it is replaced rather
/// than trusted.
fn ensure_egress_proxy(
    paths: &StatePaths,
    allow: &[String],
    brokers: &[crate::config::BrokerDecl],
    resolved_broker_values: &std::collections::BTreeMap<String, zeroize::Zeroizing<String>>,
    tls_ca: Option<String>,
) -> Result<(u16, String), UpError> {
    // `is_same_process`, not `is_process_alive`: a resurrected unrelated
    // process at a reused pid would otherwise pass as "our proxy is
    // still running", skip spawning a real one, and leave egress
    // completely unfiltered — a silent security downgrade, and arguably
    // worse than the sibling bug in `terminate_and_wait` (signaling the
    // wrong process is at least noisy).
    if let Some((pid, start_time)) = state::read_pidfile(&paths.proxy_pidfile)?
        && state::is_same_process(pid, start_time)
        && let Some(meta) = state::read_meta(&paths.meta)?
        && let (Some(port), Some(token)) = (meta.proxy_port, meta.proxy_token)
        // A live proxy serves the routes it was started with, so it is
        // reused only for the same brokers; otherwise it is replaced.
        && meta.brokers == brokers
    {
        return Ok((port, token));
    }
    stop_orphaned_egress_proxy(paths).map_err(UpError::State)?;
    // Values come from resolved `[agent.credentials]` or the host shell,
    // and go to the proxy's stdin and nowhere else.
    let routes: Vec<crate::proxy::BrokerRoute> = brokers
        .iter()
        .enumerate()
        .map(|(i, b)| {
            let value = resolved_broker_values
                .get(&b.env)
                .map(|z| z.to_string())
                .unwrap_or_else(|| std::env::var(&b.env).unwrap_or_default());
            crate::proxy::BrokerRoute {
                prefix: crate::proxy::broker_prefix(i),
                host: b.host.clone(),
                header: b.header.clone(),
                env: b.env.clone(),
                placeholder: b.placeholder.clone(),
                tls_ca: tls_ca.clone(),
                value,
            }
        })
        .collect();
    let exe = keeper_exe()?;
    let spawned = crate::proxy::spawn(&exe, paths, allow, &routes);
    drop(routes);
    let (pid, port, token) =
        spawned.map_err(|e| UpError::Keeper(format!("starting egress proxy: {e}")))?;
    state::write_pidfile(&paths.proxy_pidfile, pid)?;
    Ok((port, token))
}

/// The checks on `[[credentials.broker]]` that need the project or the
/// shell, at layer `config`, before any state exists (4b.1, 4b.5). Each
/// refuses rather than downgrading to delivering the value.
fn check_brokers(
    manifest: &Manifest,
    brokers: &[crate::config::BrokerDecl],
) -> Result<(), UpError> {
    if brokers.is_empty() {
        return Ok(());
    }
    let compiled = policy::compile(manifest);
    check_brokers_with_policy(&compiled, manifest, brokers, &Default::default())
}

fn check_brokers_with_policy(
    compiled: &policy::CompiledPolicy,
    manifest: &Manifest,
    brokers: &[crate::config::BrokerDecl],
    resolved_broker_values: &std::collections::BTreeMap<String, zeroize::Zeroizing<String>>,
) -> Result<(), UpError> {
    if brokers.is_empty() {
        return Ok(());
    }
    for b in brokers {
        let key = format!("credentials.broker (`{}`)", b.env);
        if !compiled.network_block {
            return Err(UpError::Config(format!(
                "{key}: this project's `network.default` is \"allow\", so its traffic need \
                 not pass the proxy that injects the credential; a brokered credential needs \
                 `network.default = \"deny\"` with `{}` in `network.allow`",
                b.host
            )));
        }
        if !policy::why_host(compiled, &b.host).allowed {
            return Err(UpError::Config(format!(
                "{key}: `{}` is not in this project's `network.allow`; brokering grants no \
                 egress of its own, so add the host there",
                b.host
            )));
        }
        for name in [&b.env, &b.endpoint_env] {
            if manifest.env.vars.contains_key(name) {
                return Err(UpError::Config(format!(
                    "{key}: `{name}` is also set by this project's `[env.vars]`; one is your \
                     broker's and the other a committed value — remove it from whichever you \
                     did not mean"
                )));
            }
        }
        if !resolved_broker_values.contains_key(&b.env) && std::env::var_os(&b.env).is_none() {
            return Err(UpError::Config(format!(
                "{key}: `{}` is not set in this shell, and the proxy reads the real value from \
                 it; set it, or remove the entry from your user configuration",
                b.env
            )));
        }
    }
    Ok(())
}

fn stop_orphaned_egress_proxy(paths: &StatePaths) -> io::Result<()> {
    state::terminate_and_wait(&paths.proxy_pidfile, TERMINATE_GRACE_PERIOD);
    let _ = std::fs::remove_file(&paths.proxy_pidfile);
    Ok(())
}

/// Resolves `isolation` to the concrete backend string `status`/`meta.json`
/// The concrete backend recorded in `meta.json` and shown by `status`.
///
/// A constant since `remove-gvisor-backend`: there is one backend, so
/// there is nothing to resolve and nothing that can fail. Kept as a named
/// value rather than inlined because `meta.json` records it and `status`
/// prints it, and a future second backend (the criteria are in that
/// change's design.md, G5's trait is still here) reintroduces the choice
/// at exactly this point.
pub const RESOLVED_BACKEND: &str = "process";

/// The `process` tier's supervisor sequence — today's `up`, unchanged in
/// every particular, just extracted so [`up`] can dispatch to it or to
/// [`up_hardened`] from one shared prefix (state dir, provider
/// resolution, meta).
// `shell` and `provider_grants` are passed in rather than derived here,
// even though both could be: they are computed once in [`up`] so that
// `Meta` and the compiled profile cannot disagree about the shell's
// grant, and recomputing either here would reintroduce exactly the
// divergence that guarantee exists to prevent. Same allow, and same
// reason, as `spawn_keeper` below.
#[allow(clippy::too_many_arguments)]
fn up_process(
    // Passed down rather than re-derived from `manifest.env.provider`: this
    // is the third of the provider entry points `up` uses (rule
    // attribution), and a seam that covered resolution and fingerprinting
    // but let this one fall back to a name lookup would attribute an
    // injected row's grants to whatever the manifest happened to say.
    provider: &dyn crate::provider::ProviderEntry,
    manifest: &Manifest,
    effective: &crate::trust::EffectiveManifest,
    git_protections: &[PathBuf],
    project_root: &Path,
    paths: &StatePaths,
    opts: &UpOptions,
    outcome: UpOutcome,
    resolution: &Resolution,
    shell_choice: &crate::runtime::layer::ShellChoice,
    provider_grants: &[String],
    trust_store: &[String],
    proxy: Option<(u16, String)>,
    // The tooling layer's origin tag and its record, as `Meta` holds it, so
    // the grant compiled here is the one `policy --render` reconstructs.
    tools: Option<(&'static str, &state::ToolsRecord)>,
    macos_sdk_grant: Option<&str>,
    brew_prefix: Option<&str>,
    brew_hosts: &[String],
    exe: &Path,
    runtime_plan: &crate::runtime::RuntimePlan,
    prepared: Option<&PreparedAgent>,
    agent_shell: Option<&str>,
) -> Result<UpOutcome, UpError> {
    // The keeper binary itself must be readable+executable inside the
    // boundary it's about to apply to itself — no baseline group can know
    // where *this build* of devcroft lives. Compiled as a rule with an
    // origin (`with_keeper_exe_grant`) rather than appended after the
    // fact, so it shows up in `policy --render`/`why` like every other
    // grant (own-policy-baseline task 6.1).
    let shell = &shell_choice.shell;
    let compiled = policy::compile_effective(effective)
        .with_readonly_protect(git_protections)
        .with_keeper_exe_grant(exe.to_string_lossy().into_owned())
        .with_provider_grants(provider.static_name(), provider_grants)
        .with_trust_store(trust_store);
    let temp = (provider.native().is_none())
        .then(|| crate::runtime::local_temp::start(&paths.root))
        .transpose()?;
    let compiled = match &temp {
        Some(path) if cfg!(target_os = "macos") => compiled.with_local_temp(path),
        _ => compiled,
    };
    let compiled = match tools {
        Some((origin, record)) => compiled.with_tools_grants(origin, &record.grants),
        None => compiled,
    };
    // `proxy_port` was already spawned/reused and recorded in `Meta` by
    // the caller (`up`), before this function ever ran — see its own
    // module-level comment for why the proxy has to exist independently
    // of anything computed here.
    let effective_brokers: &[crate::config::BrokerDecl] = prepared
        .map(|p| p.effective_brokers.as_slice())
        .unwrap_or(opts.brokers);
    let artifact_for_home = crate::services::artifact_dir(project_root, &manifest.sandbox.name);
    let sandbox_home_for_policy = artifact_for_home.join("home");
    crate::runtime::owned_dir::OwnedDir::open(&artifact_for_home, "home").map_err(|e| {
        UpError::Config(format!(
            "sandbox HOME {}: {e}",
            sandbox_home_for_policy.display()
        ))
    })?;
    let compiled = match prepared {
        Some(p) => match &p.next_state {
            state::AgentMetaState::Selected(rec) => compiled
                .with_agent(
                    policy::leak_origin_name(&rec.recipe),
                    p.materialized.as_ref().map(|m| m.content_dir.as_path()),
                    &rec.resolved_recipe.requires.system_data,
                    &sandbox_home_for_policy,
                    &rec.resolved_recipe.hosts,
                    &rec.resolved_recipe.launch_env,
                )
                .with_agent_shell(
                    policy::leak_origin_name(&rec.recipe),
                    &rec.resolved_recipe.requires.shell_env,
                    agent_shell,
                ),
            _ => compiled,
        },
        None => compiled,
    };
    let compiled = match proxy {
        Some((port, _)) => compiled
            .with_proxy_port(port)
            .with_brokers(effective_brokers),
        None => compiled,
    };
    // The service supervisor binds its own control socket *inside* the
    // sandbox, and on macOS that needs an explicit grant: Seatbelt treats
    // AF_UNIX `bind` as network activity, so `network.default = "deny"`
    // refuses it even though the socket sits in the granted project root
    // (`add-macos-unix-socket-scoping`; measured — every declared service
    // died with `bind: operation not permitted` and the supervisor never
    // started). Folded in here rather than in `prepare_services` below,
    // because the compiled policy and its plan are built before that runs
    // and the keeper restricts itself from the plan.
    //
    // The condition mirrors `prepare_services`' own gate deliberately: a
    // sandbox that will not start services must not carry a grant for a
    // socket nothing will create.
    let compiled = if !opts.skip_hooks && !resolution.services.declared().is_empty() {
        compiled.with_unix_socket_bind(
            crate::services::socket_path(project_root, &manifest.sandbox.name)
                .to_string_lossy()
                .into_owned(),
            policy::Origin::Baseline,
        )
    } else {
        compiled
    };
    // `ssh.forward_agent` (`own-sandbox-environment` D5). The key parsed and
    // validated since the MVP, has a scenario in `add-mvp-core`'s ssh spec, and
    // **nothing implemented it** — while `SSH_AUTH_SOCK` reached the sandbox
    // anyway, by inheritance, whatever the key said. Closing the environment
    // made both halves fixable in one place.
    //
    // Three grants, and the third is the one that is not obvious. Measured on
    // macOS: with the variable forwarded *and* the socket's directory granted
    // read-write, `ssh-add -l` still answered `Operation not permitted` —
    // Seatbelt classifies the AF_UNIX `connect` as network activity, so
    // `network.default = "deny"` refuses it on an axis the filesystem grant
    // never touches. The same probe under `default = "allow"` succeeded, which
    // is what identifies the axis rather than guessing at it.
    //
    // Linux is unverified: Landlock mediates no AF_UNIX operation, so the
    // socket grant should be inert there, but a sandbox with a mount view also
    // needs the path to exist inside it.
    let agent_socket = manifest
        .ssh
        .forward_agent
        .then(|| std::env::var("SSH_AUTH_SOCK").ok())
        .flatten();
    let compiled = match &agent_socket {
        Some(sock) => compiled
            .with_unix_socket_bind(sock.clone(), policy::Origin::Manifest("ssh.forward_agent"))
            .with_read(sock.clone(), policy::Origin::Manifest("ssh.forward_agent")),
        None => compiled,
    };

    // Whether services will start: `prepare_services`' own gate, needed
    // before it runs because isolation and allocation depend on it.
    let starts_services = !opts.skip_hooks && !resolution.services.declared().is_empty();

    // The port-collision fix (README's own "Why"): a sandbox that
    // declares ports or services gets its own network namespace, so its
    // declared ports have a private table instead of the host's shared
    // one.
    //
    // This used to require zero egress, on the reasoning that an
    // isolated namespace has no route to the host-bound proxy and no
    // forwarding helper exists. That was measured and turned out wrong:
    // a *pathname unix socket crosses a network namespace*, so the proxy
    // gained a unix listener and the keeper relays to it from inside the
    // namespace. Both properties now hold at once, which is what an agent
    // actually needs — its own Postgres and its own filtered egress.
    //
    // Probed rather than assumed, and only when actually wanted — the
    // probe forks a real child (`fleet::netns::probe`), which is not
    // free, so a sandbox that doesn't qualify never pays for it. An
    // unsupported host degrades rather than fails `up`: the sandbox
    // still comes up, just back on the host's shared port table, which
    // is where every sandbox already was before this existed. Degrading
    // silently would violate CLAUDE.md's "Degraded capabilities are
    // surfaced, never silent" invariant, so this warns once.
    let wants_isolation = compiled.wants_network_isolation(starts_services)
        // The relay binds the proxy's own port number inside the
        // namespace; if this manifest also declared that number, the
        // relay would fail to bind and egress would vanish. Isolation is
        // the half that gets dropped, since the collision it prevents is
        // less costly than the egress it would break.
        && match &proxy {
            Some((port, _)) if compiled.proxy_port_collides_with_declared_ports(*port) => {
                if compiled.network_loopback_any {
                    return Err(UpError::Backend(format!(
                        "network.loopback = \"any\" needs this sandbox's own network \
                         namespace, which is skipped because the egress proxy was assigned \
                         port {port}, also declared in `network.ports`; re-run `up` to draw \
                         a different proxy port"
                    )));
                }
                eprintln!(
                    "devcroft: warning: network isolation is skipped for this sandbox: \
                     the egress proxy was assigned port {port}, which this manifest also \
                     declares in `network.ports` (fallback: shared host port table; \
                     re-run `up` to draw a different proxy port)"
                );
                false
            }
            _ => true,
        };
    let isolate_network = wants_isolation
        && match crate::fleet::netns::probe(exe) {
            Ok(true) => true,
            Ok(false) | Err(_) => {
                // Probed already at the top of `up`; failing now is a race,
                // and still a refusal for the same reason.
                if compiled.network_loopback_any {
                    return Err(UpError::Backend(
                        "network.loopback = \"any\" needs a network namespace of the \
                         sandbox's own, and this host could not create one"
                            .to_string(),
                    ));
                }
                warn_network_isolation_degraded(&compiled, starts_services);
                false
            }
        };

    // Port allocation (`add-port-allocation`), only where this sandbox
    // shares the host's loopback: with its own namespace, a declared port
    // is private already and allocating would only make it unpredictable.
    // Checked and chosen here, before the plan, since an allocated port is
    // a rule the plan must carry, with origin `allocated`.
    let requests = super::ports::requests(&manifest.network.services);
    let allocations = if isolate_network || requests.is_empty() {
        Vec::new()
    } else {
        super::ports::check_substitutable(&requests, resolution.services.declared())
            .map_err(UpError::Config)?;
        let previous = state::read_meta(&paths.meta)?
            .map(|m| m.allocations)
            .unwrap_or_default();
        let reserved: Vec<u16> = state::recorded_allocations()?
            .into_iter()
            .filter(|a| !previous.contains(a))
            .map(|a| a.port)
            .collect();
        let allocated = super::ports::allocate(&requests, &previous, &reserved)?;
        for change in &allocated.changed {
            eprintln!("devcroft: note: port allocation changed: {change}");
        }
        allocated.allocations
    };
    // With a namespace, a `var`-only request's port is the provider's own.
    let service_ports = if isolate_network {
        super::ports::declared_ports(&manifest.network.services, resolution.services.declared())
    } else {
        Vec::new()
    };
    // A PID namespace of its own, with a fresh procfs, where the host can
    // give one (`add-up-pid-namespace`): decided here, before the plan,
    // because the plan grants `/proc` only then (D3, D4). Without one, `/proc`
    // is the host's and stays ungranted; that is said once.
    let mount_supported = matches!(crate::fleet::mount::probe(exe), Ok(true));
    let own_procfs = cfg!(target_os = "linux")
        && mount_supported
        && match crate::fleet::mount::probe_pid_namespace(exe) {
            Ok(true) => true,
            Ok(false) | Err(_) => {
                eprintln!(
                    "devcroft: warning: process isolation is unavailable: this host cannot \
                     mount a fresh /proc in a user and PID namespace (in Docker, run the \
                     container with `--security-opt systempaths=unconfined`) (fallback: the \
                     sandbox shares the host's PID namespace and /proc stays ungranted, so a \
                     runtime that reads its own /proc, such as a Bun-built agent, fails)"
                );
                false
            }
        };
    let compiled = if own_procfs {
        compiled.with_own_procfs()
    } else {
        compiled
    };
    // Recorded now, read-modify-write: everything else in `meta.json` was
    // just written by `up_with_provider` and is left as it is. All three are
    // grants `policy --render` must show and can only learn from here.
    let service_port_bindings = super::ports::resolved_service_bindings(
        &manifest.network.services,
        resolution.services.declared(),
        &allocations,
    );
    if let Some(mut meta) = state::read_meta(&paths.meta)? {
        meta.allocations = allocations.clone();
        meta.service_ports = service_ports.clone();
        meta.own_procfs = own_procfs;
        meta.network_isolated = Some(isolate_network);
        meta.declared_ports = manifest.network.ports.clone();
        meta.service_port_bindings = service_port_bindings;
        state::write_meta(&paths.meta, &meta)?;
    }
    let compiled = compiled.with_service_ports(service_ports);
    let compiled = compiled.with_allocations(
        allocations
            .iter()
            .map(|a| (a.service.clone(), a.var.clone(), a.port)),
    );

    // devcroft's runtime (`add-own-userland` 3.1, `pin-runtime-artifact-binary`):
    // one link per utility to the pinned immutable runtime object, plus its
    // own grant, before the plan, so the keeper restricts itself with it.
    let artifact_dir = crate::services::artifact_dir(project_root, &manifest.sandbox.name);
    let runtime_dir = artifact_dir.join(crate::runtime::DIR);
    crate::runtime::materialize(&artifact_dir, &runtime_plan.binary)?;
    // The namespace directory exists before the plan resolves its grant and
    // is filled below, from the `PATH` and grants that plan yields.
    crate::runtime::owned_dir::OwnedDir::open(&artifact_dir, crate::runtime::namespace::DIR)?;
    // What the sandbox itself writes there; the rest is read-only inside.
    for dir in ["home", crate::services::RUN_DIR] {
        crate::runtime::owned_dir::OwnedDir::open(&artifact_dir, dir)?;
    }
    // Native mode gets no redirect (`add-macos-exec-redirect` 2.5).
    let redirect_lib = (provider.native().is_none())
        .then(|| runtime_plan.redirect_lib.clone())
        .flatten();
    let compiled = compiled
        .with_runtime_dirs(&artifact_dir, runtime_plan.generation, false)
        .with_runtime_object(
            &runtime_plan.object_dir,
            &runtime_plan.host_libraries,
            runtime_plan.generation,
        );
    let compiled = match macos_sdk_grant {
        Some(sdk) => compiled.with_macos_sdk_grant(sdk),
        None => compiled,
    };
    let compiled = match brew_prefix {
        Some(prefix) => compiled.with_brew_prefix(prefix),
        None => compiled,
    }
    .with_brew_hosts(brew_hosts);

    // Who the sandbox's user is, in its view (`fleet::mount::Identity`):
    // only where there is a view, and only for the paths no grant covers.
    let mut sandbox_identity = crate::identity::SandboxIdentity::shared(&manifest.identity.user);
    if redirect_lib.is_some() && temp.is_some() {
        sandbox_identity.user.clone_from(&manifest.identity.user);
    }
    let compiled = compiled.with_sandbox_identity(sandbox_identity.clone());
    let identity = (cfg!(target_os = "linux") && mount_supported).then(|| {
        crate::fleet::mount::Identity::new(
            &sandbox_identity,
            &compiled,
            &shell.path,
            &artifact_dir.join("home"),
            // An `up` sandbox sees the host's name (no UTS namespace of its own).
            host_name(),
        )
    });
    if redirect_lib.is_some() && temp.is_some() {
        eprintln!(
            "devcroft: macOS presents the cooperative user name {:?} to processes with the redirect library; kernel uid {} is the host user's",
            sandbox_identity.user, sandbox_identity.uid,
        );
    } else if !cfg!(target_os = "linux") {
        eprintln!(
            "devcroft: this sandbox runs as you, {} (uid {}): this platform maps no ids, so \
             the name {:?} is not available inside",
            sandbox_identity.user, sandbox_identity.uid, manifest.identity.user
        );
    }
    let compiled = match &identity {
        Some(identity) => compiled.with_identity(&identity.write),
        None => compiled,
    };
    if let Some(mut meta) = state::read_meta(&paths.meta)? {
        meta.identity = identity.clone();
        meta.sandbox_identity = Some(sandbox_identity.clone());
        state::write_meta(&paths.meta, &meta)?;
    }

    if let Err(overlap) = compiled.check_effective_grants(project_root) {
        return Err(match overlap.layer() {
            policy::OverlapLayer::Config => UpError::Config(overlap.to_string()),
            policy::OverlapLayer::Provider => UpError::Provider(
                crate::provider::ProviderError::ResolutionFailed(overlap.to_string()),
            ),
            policy::OverlapLayer::Backend => UpError::Backend(overlap.to_string()),
        });
    }

    let plan = compiled.to_capability_plan();
    // Validated host-side, before anything is created — the keeper (task
    // group 4) re-derives the identical `CapabilitySet` from the same
    // plan right before self-restricting, but doing it here too means a
    // `CapabilitySetError::DenyOverlapsAllow` fails `up` at the `config`
    // layer immediately, before a listener exists or a process spawns,
    // rather than surfacing as an opaque keeper-startup failure.
    plan.to_capability_set(project_root)
        .map_err(|e| UpError::Policy(e.to_string()))?;

    // The same resolved grants Landlock's own `CapabilitySet` above was
    // just built from — `resolved_grants` and `to_capability_set` share
    // one resolver (`policy/capability_set.rs`) precisely so the mount
    // view built from this can never diverge from what Landlock grants.
    let mount_grants = plan
        .resolved_grants(project_root)
        .map_err(|e| UpError::Policy(e.to_string()))?;
    // Neither the activation script (project code, which runs under this
    // filesystem in provisioning) nor a session may hold package-manager
    // authority (`sandbox-provisioning` P2b; the policy spec's "A profile
    // exposing daemon authority to project code is rejected"). Fleet refused
    // this all along; `up` did not, and a grant of the socket's directory let
    // a hook query the daemon (measured 2026-11-05).
    refuse_package_manager_authority(&mount_grants)?;

    // The brew prefix's `bin` and `sbin` (`add-brew-package-layer` D7).
    let personal_path: Vec<PathBuf> = brew_prefix
        .map(|p| vec![Path::new(p).join("bin"), Path::new(p).join("sbin")])
        .unwrap_or_default();
    if brew_prefix.is_some() {
        warn_if_project_exports_brew(
            project_path(
                &resolution.env,
                &resolution.unset,
                tools.map(|(_, record)| record.path_entries.as_slice()),
                manifest,
            )
            .as_deref(),
        );
    }
    // The sandbox's one `PATH` (`add-own-userland` D3), computed here so the
    // base-runtime record below and the keeper's environment further down
    // are the same value.
    let sandbox_path_value = {
        let roots: Vec<PathBuf> = mount_grants.iter().map(|g| g.path.clone()).collect();
        sandbox_path(
            project_path(
                &resolution.env,
                &resolution.unset,
                tools.map(|(_, record)| record.path_entries.as_slice()),
                manifest,
            )
            .as_deref(),
            &personal_path,
            shell.path.parent(),
            Some(&runtime_dir),
            &roots,
        )
    };
    // Rule B (`add-own-userland` 4.1): one target per base name.
    let namespace = {
        let roots: Vec<PathBuf> = mount_grants.iter().map(|g| g.path.clone()).collect();
        crate::runtime::namespace::compute(
            &sandbox_path_value,
            &shell.path,
            Some(&runtime_dir),
            &roots,
        )
    };
    crate::runtime::owned_dir::sync_links(
        &artifact_dir,
        crate::runtime::namespace::DIR,
        &namespace,
    )?;
    // What a Linux view holds for it.
    let view_entries = {
        let roots: Vec<PathBuf> = mount_grants.iter().map(|g| g.path.clone()).collect();
        crate::runtime::namespace::view_entries(&namespace, &roots)
    };
    let runtime_view = crate::runtime::namespace::RuntimeView::new(
        &view_entries,
        &runtime_dir,
        &runtime_plan.binary,
        &plan,
    );

    // Where shell and userland resolve (`add-runtime-provenance`), from the
    // same grants, view entries and `PATH` the sandbox gets — computed, not
    // probed. Recorded in `Meta` and in the policy artifact, and warned
    // about once when anything resolves to the host.
    let base_runtime = base_runtime_record(
        &sandbox_path_value,
        &mount_grants,
        provider.static_name(),
        // A view exists exactly where mount isolation is supported; Linux
        // without it is refused just below.
        mount_supported.then_some(view_entries.as_slice()),
        &runtime_dir,
        provider.native(),
        redirect_lib.is_some().then_some(namespace.as_slice()),
    );
    if let Some(warning) = base_runtime.host_warning() {
        eprintln!("devcroft: warning: {warning}");
    }
    if let Some(mut meta) = state::read_meta(&paths.meta)? {
        meta.base_runtime = Some(base_runtime.clone());
        state::write_meta(&paths.meta, &meta)?;
    }
    let compiled = compiled.with_base_runtime(Some(base_runtime));

    // Mount isolation fails closed on Linux (design.md M4: "does not
    // fall back to the host's namespace") but degrades like network
    // isolation on every other platform — the two are not the same
    // claim, and treating them alike was a regression found by
    // adversarial review, not a deliberate scope decision recorded
    // anywhere. M4's own reasoning is specifically about a Linux host
    // that *should* have unprivileged user namespaces but doesn't, for
    // a host-specific reason (an old kernel, a restrictive container) —
    // the same "should normally work" framing `netns`'s own degrade
    // already uses below. macOS is a structurally different case: there
    // is no Linux namespace primitive to fail closed *about*, Seatbelt
    // already provided a real, working boundary before this change
    // existed, and failing every macOS `up` outright would be removing
    // that boundary entirely rather than tightening it. Probed and
    // decided *here*, before any listener exists or state is written,
    // for the identical reason the deny-overlap check above runs before
    // anything is created.
    let isolate_filesystem = match (cfg!(target_os = "linux"), mount_supported) {
        (_, true) => true,
        (true, false) => {
            return Err(UpError::Backend(
                "this host cannot create unprivileged mount namespaces, which \
                 manifest protection and every sandbox's filesystem view require \
                 (see `devcroft doctor`)"
                    .to_string(),
            ));
        }
        (false, false) => {
            // What the fallback actually costs depends on this sandbox's
            // own network mode, so the warning says which case it is
            // rather than asserting the worse one unconditionally. The
            // unix-socket half was measured on macOS 15.7.4 against a
            // real nix daemon socket (add-macos-unix-socket-scoping task
            // 0): Seatbelt classifies unix-socket connect() as
            // network-outbound, so a deny-default sandbox refuses it
            // (EPERM) with no mount view involved. Claiming it "remains
            // reachable" there was simply false, and this is the first
            // thing a macOS user sees.
            let deny_default = plan.network_block || plan.network_proxy_port.is_some();
            let residual = if deny_default {
                "this sandbox's `network.default = \"deny\"` still denies \
                 connect() to any unix socket it was not granted, on the network \
                 axis instead — but nothing narrows what the sandbox can *see*"
            } else {
                "and because this sandbox does not set `network.default = \
                 \"deny\"`, a world-accessible unix socket outside the compiled \
                 policy remains reachable"
            };
            eprintln!(
                "devcroft: warning: mount isolation is unavailable on this platform \
                 (fallback: this sandbox is confined by Seatbelt alone, the same \
                 boundary every sandbox had before add-mount-isolation; {residual} \
                 — see `devcroft doctor` and docs/known-gaps.md)"
            );
            false
        }
    };

    // Kept for inspection/debugging parity with what `down` has always
    // promised ("down must keep compiled policy") — no longer a nono
    // profile nono-cli consumes (use-nono-library task 4.4), just
    // devcroft's own compiled-policy dump.
    std::fs::write(
        &paths.profile,
        serde_json::to_string_pretty(&plan).expect("CapabilityPlan serialization is infallible"),
    )?;

    // The same compiled policy, origins included, where this sandbox can
    // read it (`fix-silent-policy-degradation` D3): from the value the plan
    // above was derived from, after which nothing changes it, so the two
    // cannot disagree. Not the plan: it drops origins, and an origin is the
    // whole of a `why` answer. Fatal, as failing to restrict is: a sandbox
    // whose policy cannot be inspected from inside it does not meet the
    // invariant it is started under.
    crate::services::ignore_artifacts(project_root)?;
    let artifact = crate::services::PolicyArtifact::new(compiled.clone())
        .with_provider(&manifest.env.provider)
        .to_json();
    // Beside it, the binary the denial hook runs (`services::EXE_LINK`).
    crate::services::write_policy_artifact(&artifact_dir, &artifact, &runtime_plan.binary)?;
    // After the artifact, so a record naming a digest always has the file
    // it names; an `up` that fails between the two leaves the old digest,
    // which no longer matches, and the host falls back to reconstructing.
    if let Some(mut meta) = state::read_meta(&paths.meta)? {
        meta.policy_digest = Some(state::policy_digest(artifact.as_bytes()));
        state::write_meta(&paths.meta, &meta)?;
    }

    // Listener created BEFORE restriction (CLAUDE.md's listener-before-
    // restriction ordering, proven by the task 1.1/1.2 spike): its fd
    // survives the exec below, which is the only reason the socket stays
    // reachable once the keeper can no longer widen its own boundary.
    let _ = std::fs::remove_file(&paths.socket); // a stale file would fail bind()
    let listener = UnixListener::bind(&paths.socket)?;
    // 0600, for the same belt-and-suspenders reason the ssh socket below
    // has always had it. This used to be left at whatever umask produced
    // (0755 here), protected only by the 0700 root — which is real, but
    // is the *only* thing protecting it, and `up`'s own state-dir
    // creation above notes that a root existing from before that mode
    // was set keeps its old permissions. Asymmetric in the wrong
    // direction, too: this is the spawn protocol, so it is the more
    // sensitive of the two sockets, not the less. Found by adversarial
    // review; no spec required it, which was itself the gap.
    std::fs::set_permissions(&paths.socket, std::fs::Permissions::from_mode(0o600))?;
    // `FD_CLOEXEC` stays set here: `spawn_keeper` clears it in the forked
    // child only (`pass_fds`). Clearing it in this process -- as this did
    // until 2026-11-09 -- let any child another thread spawned inherit the
    // listener for good, and an in-process caller running several `up`s
    // at once (the test suite) leaked every sandbox's listeners into every
    // subprocess. A leaked listener keeps a removed sandbox's socket
    // accepting connections nobody will ever answer: `ps`, querying a
    // keeper that had just gone, blocked forever on one (measured).

    // The ssh server's socket (ssh spec, task 6.1): same listener-before-
    // restriction reasoning as the control socket above, plus its own
    // mode-0600 requirement (belt-and-suspenders alongside the 0700 root
    // — either alone already blocks every other user).
    let _ = std::fs::remove_file(&paths.ssh_socket);
    let ssh_listener = UnixListener::bind(&paths.ssh_socket)?;
    std::fs::set_permissions(&paths.ssh_socket, std::fs::Permissions::from_mode(0o600))?;

    // Both key materials are generated/resolved host-side because the
    // keeper cannot read either back off disk itself once sandboxed —
    // everything under `policy::DEVCROFT_DATA_DIR` (this whole state
    // dir included) is baseline-denied, even to the keeper's own
    // process. `spawn_keeper` hands both down as env vars instead (see
    // `ssh::start_from_env`).
    let (client_private_path, client_public_path) = state::client_key_paths()?;
    let client_key = crate::ssh::ensure_client_keypair(&client_private_path, &client_public_path)
        .map_err(|e| UpError::Ssh(e.to_string()))?;
    let host_key = crate::ssh::generate_host_key(&paths.ssh_host_key)
        .map_err(|e| UpError::Ssh(e.to_string()))?;
    let host_key_pem = host_key
        .to_openssh(russh::keys::ssh_key::LineEnding::LF)
        .map_err(|e| UpError::Ssh(e.to_string()))?;
    let authorized_key_pem = client_key
        .public_key()
        .to_openssh()
        .map_err(|e| UpError::Ssh(e.to_string()))?;

    // `Some(name)` means "start services, using this sandbox's artifact
    // subdirectory"; `None` means there are none to start.
    let services = prepare_services(
        project_root,
        &manifest.sandbox.name,
        &manifest.env.provider,
        resolution,
        &shell.path,
        opts,
        &allocations,
    )?
    .then_some(manifest.sandbox.name.as_str());

    // Isolation moves a declared port out of the host's reach, and a user
    // running a dev server has no way to discover that except by the
    // browser failing to connect. Measured: with `default = "deny"` and
    // `ports = [18440]`, a server bound inside the sandbox answers `200`
    // through `ssh -L` and nothing at all on the host's own
    // `127.0.0.1:18440`, where before isolation it answered directly.
    //
    // CLAUDE.md's "degraded capabilities are surfaced, never silent"
    // invariant is about capabilities the *host* cannot enforce, so this
    // is not literally that case — nothing is degraded, the port works
    // exactly as granted. But the principle is the same one, and the
    // failure it prevents is identical: a user who is not told reads a
    // manifest granting a port, sees it bind, and cannot reach it.
    if isolate_network && !compiled.network_ports.is_empty() {
        let ports: Vec<String> = compiled
            .network_ports
            .iter()
            .map(|p| p.value.to_string())
            .collect();
        eprintln!(
            "devcroft: note: this sandbox has its own network namespace, so its \
             declared port(s) {} are reachable from inside it and through \
             `{}`, but not directly on \
             the host's own loopback",
            ports.join(", "),
            ssh_tunnel_hint(&manifest.sandbox.name),
        );
    }

    // design.md's Open Question 3, resolved: `NetworkMode::ProxyOnly`'s
    // kernel gate only ever permits a literal `connect()` to this port —
    // it does not redirect other destinations — so a client that never
    // looks at these variables gets denied at the kernel layer, not
    // silently mediated. Both cases (most tooling only honors one) and
    // both schemes point at the same endpoint: the proxy has no TLS
    // interception, so `HTTPS_PROXY` names a plain-`http` CONNECT
    // endpoint, same as every other forward proxy's convention.
    let mut env = resolution.env.clone();
    // The tooling layer's `PATH` entries, after the project's and before the
    // manifest's `[env.vars]`, which keeps the last word as it always had
    // (`tooling` spec: "Tooling contributes PATH entries only"). Nothing else
    // of the layer's environment reaches here. A project that unset `PATH`
    // gets the layer's alone, rather than the layer silently vanishing with
    // the variable.
    let mut unset = resolution.unset.clone();
    if let Some((_, record)) = tools {
        let project = env
            .get("PATH")
            .filter(|_| !unset.iter().any(|k| k == "PATH"))
            .cloned();
        unset.retain(|k| k != "PATH");
        env.insert(
            "PATH".to_string(),
            crate::tooling::compose_path(project.as_deref(), &record.path_entries),
        );
    }
    apply_manifest_env(manifest, &mut env);
    // `add-session-locale`: the default `LANG`, or the reason there is
    // none, over the composed environment, once, and recorded for `status`.
    let session_locale =
        crate::locale::resolve(provider.static_name(), &resolution.env, manifest, &mut env);
    if let Some(mut meta) = state::read_meta(&paths.meta)? {
        meta.session_locale = Some(session_locale);
        state::write_meta(&paths.meta, &meta)?;
    }
    if let Some(temp) = &temp {
        apply_temp_env(
            &mut env,
            &mut unset,
            temp,
            &compiled,
            &mount_grants,
            project_root,
        );
    }
    // The `PATH` computed above from these same steps, with the shell's and
    // the runtime's directories and without the unreachable host tail
    // (`sandbox_path`). One value, so the record cannot disagree with it.
    unset.retain(|k| k != "PATH");
    env.insert("PATH".to_string(), sandbox_path_value.clone());
    // The brew applet finds its prefix here (`add-brew-package-layer`); the
    // variable is Homebrew's own, which bottles' scripts also read.
    if let Some(prefix) = brew_prefix {
        unset.retain(|k| k != "HOMEBREW_PREFIX");
        env.insert("HOMEBREW_PREFIX".to_owned(), prefix.to_owned());
        // So `brew` can say why its hosts are unreachable (task 4.7).
        if !manifest.network.brew {
            env.insert("DEVCROFT_BREW_NETWORK".to_owned(), "off".to_owned());
        }
    }
    // One answer for whoever asks by variable, by uid or by `HOME`.
    for key in ["USER", "LOGNAME"] {
        unset.retain(|k| k != key);
        env.insert(key.to_owned(), sandbox_identity.user.clone());
    }
    // mise's official Go drops the redirect, and so does what it starts; this
    // is how it starts a built program (`embed-brush-runtime` 2.2a).
    if let Some(lib) = &redirect_lib
        && provider.static_name() == "mise"
        && sandbox_path_value
            .split(':')
            .any(|d| Path::new(d).join("go").is_file())
    {
        match crate::runtime::redirect::go_flags(
            env.get("GOFLAGS").map(String::as_str),
            &runtime_dir.join("env"),
            lib,
            &artifact_dir.join(crate::runtime::namespace::DIR),
        ) {
            Some(flags) => {
                env.insert("GOFLAGS".to_owned(), flags);
                eprintln!(
                    "devcroft: GOFLAGS gains an -exec, so programs `go run` and `go test` start \
                     reach /bin/sh and the other base names; `go generate` starts its commands \
                     itself and does not (use `sh ./script`)"
                );
            }
            None => eprintln!(
                "devcroft: warning: GOFLAGS is left as it is (it has an -exec, or this path \
                 cannot be quoted in it), so programs `go run` and `go test` start cannot run \
                 /bin/sh or a `#!/bin/sh` script (fallback: call them by name)"
            ),
        }
    }
    // Last, so neither the environment nor `[env.vars]` can name another.
    use crate::runtime::redirect::{
        KEEPER_EXEC_LOG_VAR, KEEPER_LIB_VAR, KEEPER_NS_VAR, KEEPER_TEMP_GRANTS, KEEPER_TEMP_VAR,
        KEEPER_USER_VAR,
    };
    for key in [
        KEEPER_LIB_VAR,
        KEEPER_NS_VAR,
        KEEPER_TEMP_VAR,
        KEEPER_TEMP_GRANTS,
        KEEPER_USER_VAR,
        KEEPER_EXEC_LOG_VAR,
    ] {
        env.remove(key);
    }
    if let Some(lib) = &redirect_lib {
        let ns = artifact_dir.join(crate::runtime::namespace::DIR);
        for (key, path) in [(KEEPER_LIB_VAR, lib), (KEEPER_NS_VAR, &ns)] {
            env.insert(key.to_owned(), path.to_string_lossy().into_owned());
        }
        if let Some(temp) = &compiled.local_temp {
            env.insert(KEEPER_TEMP_VAR.to_owned(), temp.clone());
            env.insert(
                KEEPER_TEMP_GRANTS.to_owned(),
                crate::runtime::redirect::temp_grants(&mount_grants),
            );
            env.insert(KEEPER_USER_VAR.to_owned(), manifest.identity.user.clone());
        }
    }
    if std::env::var_os(crate::runtime::redirect::LOG_EXECS_VAR).is_some() {
        if redirect_lib.is_some() {
            let log = artifact_dir
                .join(crate::services::RUN_DIR)
                .join(crate::runtime::redirect::EXEC_LOG);
            eprintln!(
                "devcroft: {} is set: every exec a sandbox process makes through the redirect \
                 library is appended to {}",
                crate::runtime::redirect::LOG_EXECS_VAR,
                log.display()
            );
            env.insert(
                KEEPER_EXEC_LOG_VAR.to_owned(),
                log.to_string_lossy().into_owned(),
            );
        } else {
            eprintln!(
                "devcroft: warning: {} is set, but this sandbox has no redirect library \
                 (it is macOS-only, and native mode has none), so nothing is logged",
                crate::runtime::redirect::LOG_EXECS_VAR
            );
        }
    }
    // The user's credentials, from this shell (checked present above). Their
    // values go to the keeper's environment and nowhere else: not `Meta`,
    // which records the names, not the policy, and not the log.
    for name in opts.credentials {
        if let Ok(value) = std::env::var(name) {
            env.insert(name.clone(), value);
        }
    }

    // The other half of `ssh.forward_agent`: the variable itself. Without the
    // grants folded into the policy above this would be a path the sandbox can
    // name and not reach — the confusing failure the key existed to avoid.
    if manifest.ssh.forward_agent
        && let Ok(sock) = std::env::var("SSH_AUTH_SOCK")
    {
        env.insert("SSH_AUTH_SOCK".to_string(), sock);
    }

    // Allocated ports reach sessions too (`exec`, `shell`), last so they
    // win over whatever the provider or the manifest set for the name.
    for a in &allocations {
        env.insert(a.var.clone(), a.port.to_string());
    }
    // Remove recipe credential variables from anything inherited before
    // applying broker placeholders/endpoints last.
    let mut protected_broker_vars: Vec<String> = Vec::new();
    for var in prepared
        .map(|p| p.removed_cred_vars.as_slice())
        .unwrap_or(&[])
    {
        if resolution.env.contains_key(var) {
            println!(
                "devcroft: removed credential variable `{var}` from sandbox environment (brokered)"
            );
        }
        env.remove(var);
        if !protected_broker_vars.contains(var) {
            protected_broker_vars.push(var.clone());
        }
    }
    if let Some((port, token)) = &proxy {
        // Userinfo in the proxy URL, not a bespoke header or env var:
        // every standard HTTP client already turns `user@host` in a
        // proxy URL into `Proxy-Authorization: Basic <base64(user:)>`
        // unprompted — this is the mechanism that lets `curl`/`git`/
        // `npm`/`pip` authenticate to this sandbox's proxy without any
        // devcroft-specific proxy support (`add-egress-proxy`'s
        // authentication requirement; `proxy::server::authorized` is the
        // matching check). `NO_PROXY` keeps loopback traffic (a test
        // hitting a `network.ports`-granted dev server) away from a proxy
        // that would deny it. Shared with fleet (`proxy::client_env`).
        //
        // **Not for an isolated sandbox**, which reaches the proxy only
        // through its unix socket, where the bridge presents the token
        // (`proxy::server::bridge_unix_to_proxy`): five of eleven coding
        // agents measured could not use userinfo, so they get a plain URL.
        let session_token = token.as_str();
        let token = if isolate_network { "" } else { token.as_str() };
        env.extend(crate::proxy::client_env(*port, token));
        // Brokered credentials (`add-agent-workload` 4b): the placeholder
        // under the variable the real value was read from, and the
        // proxy's route for its host. Last, so neither the provider, the
        // manifest nor a delivered credential can put the value back.
        for (i, b) in effective_brokers.iter().enumerate() {
            let prefix = crate::proxy::broker_prefix(i);
            env.insert(
                b.endpoint_env.clone(),
                crate::proxy::broker_endpoint(*port, &prefix),
            );
            let phantom = crate::proxy::broker_phantom(session_token, b.placeholder.as_deref())
                .ok_or_else(|| {
                    UpError::Config(format!(
                        "credentials.broker: `{}`'s placeholder does not render",
                        b.env
                    ))
                })?;
            env.insert(b.env.clone(), phantom);
            for v in [&b.env, &b.endpoint_env] {
                if !protected_broker_vars.contains(v) {
                    protected_broker_vars.push(v.clone());
                }
            }
        }
    }
    if !protected_broker_vars.is_empty() {
        env.insert(
            "DEVCROFT_PROTECTED_BROKER_VARS".to_string(),
            protected_broker_vars.join(","),
        );
    }

    // The relay is only needed when the sandbox is *both* isolated (no
    // route to host loopback) and has a proxy to reach. Either alone
    // needs nothing: an unisolated sandbox reaches the proxy's TCP port
    // directly, and an isolated one with no proxy has no egress to
    // relay. Also exactly the condition under which the mount view needs
    // the proxy socket (M3): that socket is only ever dialled by path at
    // all when the relay is what's doing the dialling — an unisolated
    // sandbox's `HTTPS_PROXY` points at the proxy's TCP port, never at
    // this path, so there is nothing for the view to grant in that case.
    let relay = isolate_network
        .then(|| {
            proxy
                .as_ref()
                .map(|(port, _)| (*port, paths.proxy_socket.clone()))
        })
        .flatten();

    // The sandbox's own home (D4). Inside the project's artifact directory:
    // the one place the sandbox both reads and writes, already ignored by
    // `init`, already removed by `rm`. `HOME` currently names the *host's*
    // home, which the baseline denies — so every tool that writes there fails,
    // and an agent's own installer cannot run at all.
    let sandbox_home = artifact_for_home.join("home");
    crate::runtime::owned_dir::OwnedDir::open(&artifact_for_home, "home")
        .map_err(|e| UpError::Config(format!("sandbox HOME {}: {e}", sandbox_home.display())))?;

    // The selected recipe's settings (`add-claude-agent-recipe` 1.4), now
    // that `env` holds the placeholder this `up` issued: the proxy's token
    // is new each time it starts, so an agent that records the key it was
    // told to use (Claude Code) is told again here. So is its port, for an
    // agent that reads its endpoint from its own file (pi, `endpoint_json`,
    // `add-agent-recipe-matrix` D11). Host-side, before the
    // keeper starts anything.
    if let Some(p) = prepared
        && let state::AgentMetaState::Selected(rec) = &p.next_state
    {
        let recipe = &rec.resolved_recipe;
        let broker = recipe.auth.broker.as_ref();
        let placeholder = broker.and_then(|b| env.get(&b.env)).map(String::as_str);
        let endpoint = broker
            .and_then(|b| env.get(&b.endpoint_env))
            .map(String::as_str);
        for problem in crate::agent_package::apply_recipe_home_settings(
            &artifact_for_home,
            recipe,
            placeholder,
            endpoint,
        ) {
            eprintln!("devcroft: warning: agent `{}`: left {problem}", rec.recipe);
        }
    }

    // Assembled here, host-side, and handed to the keeper to run before
    // it starts any service (`fix-service-hook-ordering`). The order is
    // the one `up` used to run them in and is load-bearing: the
    // provider's activation script prepares the project's environment, so
    // a `post_create` that depends on it — the common case, since that is
    // what environment setup is for — must not run first.
    //
    // `--skip-hooks` produces an empty list, which is how its promise
    // that nothing project-supplied runs is kept: there is nothing for
    // the keeper to decline to run.
    let mut keeper_hooks: Vec<(&'static str, String)> = Vec::new();
    if !opts.skip_hooks {
        if let Some(script) = &resolution.activation_script {
            keeper_hooks.push(("activation", script.clone()));
        }
        // Lifecycle spec: `post_create` runs once, after the *first*
        // successful `up` or after `--recreate`. `Recovered` means state
        // already existed, which implies it ran only if that earlier `up`
        // got past it: `post_create_pending` says it did not (a failing
        // hook, a keeper killed mid-hook). `AlreadyUp` returned above
        // without spawning anything. `post_start` runs on every keeper
        // start, so it always runs here.
        let unfinished = matches!(outcome, UpOutcome::Recovered)
            && state::read_meta(&paths.meta)?.is_some_and(|m| m.post_create_pending);
        if (matches!(outcome, UpOutcome::Started | UpOutcome::Recreated) || unfinished)
            && let Some(cmd) = &manifest.hooks.post_create
        {
            keeper_hooks.push(("post_create", cmd.clone()));
        }
        if let Some(cmd) = &manifest.hooks.post_start {
            keeper_hooks.push(("post_start", cmd.clone()));
        }
    }

    // The log was truncated before provider resolution: a confined
    // installer's output, then the provisioning process's (if any), then the
    // keeper's, all of this run. Created here when nothing installed.
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&paths.log)?;
    // The provider's activation script runs first, in its own process,
    // under the provisioning policy (`sandbox-provisioning` P2): its own
    // network allowlist, behind its own proxy, inheriting nothing from the
    // runtime's. The keeper then adopts what it exported.
    let mut provisioned = match keeper_hooks
        .iter()
        .position(|(name, _)| *name == "activation")
    {
        Some(i) => {
            let (_, script) = keeper_hooks.remove(i);
            // Provisioning has no network outside its own proxy, whatever
            // the runtime's `network.default` says, so it wants a namespace
            // of its own even when the runtime does not. It took the
            // runtime's answer: under `default = "allow"` the hook ran in the
            // host's namespace (measured, the same `/proc/self/ns/net`), with
            // Landlock closing TCP and nothing closing UDP (task 19).
            let isolate_provisioning =
                isolate_network || (!wants_isolation && provisioning_network_isolation(exe));
            Some(run_provisioning(
                exe,
                paths,
                project_root,
                &env,
                &unset,
                &sandbox_home,
                &compiled,
                &manifest.provisioning.network.allow,
                &shell.path,
                isolate_filesystem,
                isolate_provisioning,
                &mount_grants,
                &script,
                own_procfs,
                identity.as_ref(),
                &runtime_view,
            )?)
        }
        None => None,
    };
    let post_create_handed = keeper_hooks.iter().any(|(name, _)| *name == "post_create");
    if (provisioned.is_some() || post_create_handed)
        && let Some(mut meta) = state::read_meta(&paths.meta)?
    {
        meta.activation_provisioned |= provisioned.is_some();
        meta.post_create_pending = post_create_handed;
        state::write_meta(&paths.meta, &meta)?;
    }
    if let Some(overlay) = &mut provisioned {
        if let Some(temp) = &temp {
            // The activation hook may have created and exported a project
            // directory. Validate the environment it actually leaves.
            let mut effective = env.clone();
            for key in &overlay.unset {
                effective.remove(key);
            }
            effective.extend(overlay.set.clone());
            apply_temp_env(
                &mut effective,
                &mut overlay.unset,
                temp,
                &compiled,
                &mount_grants,
                project_root,
            );
            overlay.set.extend(["TMPDIR", "TMP", "TEMP"].map(|key| {
                (
                    key.to_owned(),
                    effective.remove(key).expect("temp variable"),
                )
            }));
        }
        warn_unreachable_exported_path(
            overlay,
            env.get("PATH").map(String::as_str),
            &compiled,
            project_root,
        );
        for var in &protected_broker_vars {
            overlay.set.remove(var);
        }
        overlay.unset.retain(|v| !protected_broker_vars.contains(v));
    }

    // What the prefix held before the keeper and its hooks ran: the
    // baseline a hook's claim is checked against (task 4.11).
    let brew_before = brew_prefix.map(|p| crate::brew_prefix::installed(Path::new(p)));
    let keeper_pid = spawn_keeper(
        exe,
        &listener,
        paths,
        project_root,
        &env,
        &unset,
        &sandbox_home,
        &plan,
        SshHandoff {
            listener: &ssh_listener,
            host_key_pem: &host_key_pem,
            authorized_key_pem: &authorized_key_pem,
        },
        services,
        &shell.path,
        isolate_filesystem,
        isolate_network,
        relay.clone(),
        &mount_grants,
        relay.as_ref().map(|(_, sock)| sock.as_path()),
        &keeper_hooks,
        provisioned.as_ref(),
        own_procfs,
        identity.as_ref(),
        &runtime_view,
    )
    .map_err(|e| UpError::Keeper(e.to_string()))?;
    // The keeper holds its own copies now (inherited across exec, or
    // handed to the namespace helper as dups), so this process's are
    // closed rather than leaked. They used to be `mem::forget`-ed, which
    // for a one-shot `devcroft up` changed nothing, and for any in-process
    // caller kept every listener it ever created open until it exited --
    // including a removed sandbox's, whose socket then went on accepting.
    drop(listener);
    drop(ssh_listener);

    state::write_pidfile(&paths.pidfile, keeper_pid)?;

    wait_until_responsive(paths, KEEPER_START_TIMEOUT, keeper_pid).map_err(|e| {
        // A hook that failed is not a keeper that was slow, and saying so
        // would send the reader to the wrong place. `TimedOut` is the only
        // kind this returns for actual unresponsiveness; everything else
        // already carries a reason worth printing on its own.
        UpError::Keeper(if e.kind() == io::ErrorKind::TimedOut {
            format!("keeper did not become responsive: {e}")
        } else {
            e.to_string()
        })
    })?;
    // Responsive means its hooks ran. Record what they installed into the
    // brew prefix, in the state directory the sandbox can't reach (task
    // 4.11, design D9). A failure here loses the attribution only: `status`
    // then shows "unknown", which is the truth it can prove.
    if let (Some(prefix), Some(before)) = (brew_prefix, brew_before.as_deref()) {
        let log = std::fs::read_to_string(&paths.log).unwrap_or_default();
        let now = crate::brew_prefix::installed(Path::new(prefix));
        let by_hook =
            crate::brew_prefix::attribute(&crate::brew_prefix::hook_claim(&log), before, &now);
        if let Err(e) = crate::brew_prefix::update_hook_record(
            &paths.root.join(crate::brew_prefix::HOOK_RECORD),
            &by_hook,
            &now,
        ) {
            eprintln!(
                "devcroft: warning: brew: couldn't record which formulae the hooks installed \
                 ({e}); `status` shows their origin as unknown"
            );
        }
    }
    // Responsive means its hooks succeeded: `post_create` is done.
    if post_create_handed && let Some(mut meta) = state::read_meta(&paths.meta)? {
        meta.post_create_pending = false;
        state::write_meta(&paths.meta, &meta)?;
    }

    // **And then wait for the supervisor's own socket, when there is one.**
    //
    // `wait_until_responsive` returns as soon as the keeper answers a
    // `Query`, which it does immediately after *spawning* the supervisor
    // — not after the supervisor has bound anything. Measured: `up`
    // returned 17 ms before `svc.sock` existed, so a `status` run
    // straight after `up` reported `supervisor unreachable` and every
    // service as `not started`, three times out of three, while the
    // services were in fact starting normally.
    //
    // That window is a consequence of `fix-service-hook-ordering`. Before
    // it, `up` ran the hooks *after* this point, over the control socket,
    // and their duration was what the supervisor got to bind in. Moving
    // the hooks ahead of services removed the only thing standing between
    // spawning process-compose and `up` returning — an accidental
    // dependency, and this is it made deliberate.
    //
    // **This does not wait for services to be ready**, which the
    // `services` spec forbids ("services do not block sandbox
    // availability") — a probe that never passes would hang `up` forever.
    // It waits for the supervisor's own startup, which is bounded and
    // fast, and it treats a timeout as non-fatal: the sandbox is up, and
    // `status` already has the vocabulary to report a supervisor that
    // never arrived.
    if let Some(name) = services {
        wait_for_supervisor(&crate::services::socket_path(project_root, name));
    }

    // Hooks used to run here, over the control socket, once the keeper
    // was responsive. They now run *inside* the keeper, before it starts
    // any service — see `keeper_hooks` above and
    // `hooks::run_in_keeper`. `wait_until_responsive` is what waits for
    // them, because the keeper does not accept connections until they
    // have finished.

    Ok(outcome)
}

fn apply_temp_env(
    env: &mut std::collections::BTreeMap<String, String>,
    unset: &mut Vec<String>,
    fallback: &Path,
    compiled: &policy::CompiledPolicy,
    grants: &[policy::ResolvedGrant],
    root: &Path,
) {
    const KEYS: [&str; 3] = ["TMPDIR", "TMP", "TEMP"];
    let usable = |value: &str| {
        let path = Path::new(value);
        if !path.is_absolute() {
            return None;
        }
        let real = path.canonicalize().ok()?;
        if !real.is_dir()
            || !grants.iter().any(|g| {
                g.mode == nono::AccessMode::ReadWrite
                    && real.starts_with(&g.path)
                    // Linux's /tmp is mounted fresh. Host entries below
                    // it only survive if there is a separate grant.
                    && !(cfg!(target_os = "linux")
                        && g.path == Path::new("/tmp")
                        && real != g.path)
            })
        {
            return None;
        }
        use std::os::unix::ffi::OsStrExt;
        let name = std::ffi::CString::new(real.as_os_str().as_bytes()).ok()?;
        // SAFETY: the CString is terminated and alive for the call.
        if unsafe { libc::access(name.as_ptr(), libc::W_OK | libc::X_OK) } != 0 {
            return None;
        }
        let verdict = policy::why_resolved(
            compiled,
            &real,
            root,
            std::env::var_os("HOME").as_deref().map(Path::new),
            policy::Op::Write,
        );
        // A resolved grant can cover the canonical spelling of an
        // explicitly granted symlink, even when its policy text does not.
        if !verdict.allowed && verdict.origin.is_some() {
            return None;
        }
        Some(real.to_string_lossy().into_owned())
    };
    let current = KEYS.map(|key| env.get(key).and_then(|p| usable(p)));
    let preferred = current[0]
        .clone()
        .or_else(|| current.iter().flatten().next().cloned())
        .unwrap_or_else(|| fallback.to_string_lossy().into_owned());
    for (key, value) in KEYS.into_iter().zip(current) {
        env.insert(key.to_owned(), value.unwrap_or_else(|| preferred.clone()));
        unset.retain(|k| k != key);
    }
}

/// Host-side, trusted-phase preparation for declared services, shared by
/// both tiers — the `services` change's task 3.2 requires exactly one
/// path here ("do not add a tier-specific path"), and this is it.
/// Returns whether the keeper should start services at all.
///
/// Runs before any restriction is applied, so nothing project-supplied
/// executes to produce the config; `--skip-hooks` suppresses it for the
/// same reason it suppresses hooks — one flag that guarantees nothing
/// project-supplied runs.
/// The `services` spec's "Services requested from a provider that cannot
/// supply them fail loudly", in the only shape that can actually happen.
///
/// The literal reading — a manifest asking for services under `nix` —
/// is unreachable: declarations come from the *provider's* own manifest,
/// and `devcroft.toml` has no `[services]` section of its own, so a nix
/// project has no way to ask. Task 2.4 was left open for exactly that
/// reason rather than shipping a check that could never fire.
///
/// What *is* reachable, and what users actually hit: a project carrying a
/// flox environment whose `[services]` are declared, with `devcroft.toml`
/// saying `provider = "nix"`. Those services were silently ignored — the
/// sandbox came up reporting no services at all, indistinguishable from a
/// project that declares none, which is the failure mode the whole
/// `services` spec is written against.
///
/// Deliberately narrow: it only fires when another provider devcroft
/// *supports* has real declarations sitting there. It is a "you asked for
/// this and it will not happen" check, not an invitation to scan the
/// project for anything service-shaped.
fn ensure_no_services_declared_for_another_provider(
    project_root: &Path,
    provider: &str,
    opts: &UpOptions,
) -> Result<(), UpError> {
    // `--skip-hooks` promises nothing project-supplied runs; refusing to
    // start because of services that would not have started anyway would
    // make the escape hatch useless for debugging.
    if opts.skip_hooks {
        return Ok(());
    }
    let declared = crate::provider::services_declared_by_flox(project_root);
    if declared.is_empty() {
        return Ok(());
    }
    Err(UpError::Provider(
        crate::provider::ProviderError::ResolutionFailed(format!(
            // The provider is named rather than assumed. This said
            // `nix` unconditionally, which was already wrong for devbox
            // and became wronger as providers were added — a message
            // telling a devbox user their provider is nix sends them
            // looking for a setting that is not what they wrote.
            "this project's flox environment declares {} service(s) ({}), but \
             `env.provider` is `{provider}`, which has no service concept here — \
             they would be silently ignored; set `provider = \"flox\"` to run \
             them, or remove them from the flox manifest",
            declared.len(),
            declared.join(", ")
        )),
    ))
}

fn prepare_services(
    project_root: &Path,
    sandbox_name: &str,
    provider: &str,
    resolution: &Resolution,
    shell: &Path,
    opts: &UpOptions,
    allocations: &[state::Allocation],
) -> Result<bool, UpError> {
    if let ServiceSupport::Unsupported = resolution.services {
        ensure_no_services_declared_for_another_provider(project_root, provider, opts)?;
    }
    let services = resolution.services.declared();
    if opts.skip_hooks || services.is_empty() {
        return Ok(false);
    }
    // Checked here, host-side, because the failure downstream is opaque:
    // over the `sun_path` limit, process-compose fails to bind with an
    // error naming neither the path nor the length. See
    // `services::MAX_SOCKET_PATH` — the per-sandbox subdirectory this
    // path now carries makes it one level deeper than it used to be.
    // Each allocated port replaces the provider's value for its variable in
    // the generated config, and nowhere else: not in the provider's
    // manifest, not in any command string.
    let services = super::ports::substitute(services, allocations);
    crate::services::write_config(
        project_root,
        sandbox_name,
        provider,
        &services,
        &resolution.env,
        shell,
    )
    .map_err(|e| match e {
        crate::services::ConfigError::SocketPathTooLong(msg) => UpError::Config(msg),
        crate::services::ConfigError::NoSupervisor(msg) => {
            UpError::Provider(crate::provider::ProviderError::ResolutionFailed(msg))
        }
        crate::services::ConfigError::Io(e) => UpError::from(e),
    })?;
    Ok(true)
}

/// devcroft's own variables in a keeper's environment, which sessions must
/// not inherit (`keeper::session`): everything [`KeeperEnv::vars`] adds
/// besides `SHELL` and `PATH`, which are for sessions, plus what the init
/// helper and `spawn_keeper` add. Named one by one rather than by prefix,
/// since a project may name its own variables `DEVCROFT_*` (this repository's
/// tests do) and a fleet task's process is meant to see `DEVCROFT_TASK`.
const KEEPER_INTERNAL: [&str; 19] = [
    crate::runtime::redirect::KEEPER_LIB_VAR,
    crate::runtime::redirect::KEEPER_EXEC_LOG_VAR,
    crate::runtime::redirect::KEEPER_NS_VAR,
    crate::runtime::redirect::KEEPER_TEMP_VAR,
    crate::runtime::redirect::KEEPER_TEMP_GRANTS,
    crate::runtime::redirect::KEEPER_USER_VAR,
    "DEVCROFT_CAPABILITY_PLAN",
    "DEVCROFT_SHELL",
    "DEVCROFT_START_SERVICES",
    "DEVCROFT_SANDBOX_NAME",
    "DEVCROFT_SERVICES_ROOT",
    "DEVCROFT_SANDBOX_HOME",
    "DEVCROFT_PROXY_RELAY_PORT",
    "DEVCROFT_PROXY_SOCKET",
    "DEVCROFT_PROXY_RELAY_FD",
    "DEVCROFT_ACTIVATION_PROVISIONED",
    "DEVCROFT_PROTECTED_BROKER_VARS",
    ACTIVATION_FD_ENV,
    ACTIVATION_OVERLAY_ENV,
];

/// The provisioning process's end of the pipe its activation script's
/// exports come back on (`run_provisioning`).
pub const ACTIVATION_FD_ENV: &str = "DEVCROFT_ACTIVATION_FD";

/// What the activation script exported, as `up` read it, for the keeper to
/// adopt (`spawn_keeper`).
pub const ACTIVATION_OVERLAY_ENV: &str = "DEVCROFT_ACTIVATION_OVERLAY";

/// A pipe, both ends close-on-exec: `(read, write)`.
fn pipe() -> io::Result<(std::os::fd::OwnedFd, std::os::fd::OwnedFd)> {
    use std::os::fd::FromRawFd;
    let mut fds = [0 as RawFd; 2];
    // SAFETY: `fds` is two ints; on success both are fds this process owns.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    for fd in fds {
        // SAFETY: an fd just created here.
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    // SAFETY: as above.
    Ok(unsafe {
        (
            std::os::fd::OwnedFd::from_raw_fd(fds[0]),
            std::os::fd::OwnedFd::from_raw_fd(fds[1]),
        )
    })
}

/// Whether `name` is one of devcroft's own keeper variables (see
/// `KEEPER_INTERNAL`); the hooks are `DEVCROFT_HOOK_<NAME>`.
pub(crate) fn is_keeper_internal(name: &str) -> bool {
    KEEPER_INTERNAL.contains(&name) || name.starts_with("DEVCROFT_HOOK_")
}

/// The base-runtime provenance record for a sandbox (`crate::runtime`),
/// shared by `up` and fleet so the two compute it from the same inputs.
/// `path` is the sandbox's own ([`sandbox_path`]); `view` is what a Linux
/// view holds at `/bin` and `/usr/bin`, `None` where there is no view.
pub(crate) fn base_runtime_record(
    path: &str,
    grants: &[crate::policy::ResolvedGrant],
    provider: &str,
    view: Option<&[(PathBuf, PathBuf)]>,
    runtime_dir: &Path,
    native: Option<&str>,
    namespace: Option<&[(String, PathBuf)]>,
) -> crate::runtime::provenance::Record {
    let roots: Vec<PathBuf> = grants.iter().map(|g| g.path.clone()).collect();
    let artifact_root = crate::provider::artifacts::artifacts_root().ok();
    crate::runtime::provenance::compute(&crate::runtime::provenance::Inputs {
        path,
        grants: &roots,
        artifact_root: artifact_root.as_deref(),
        provider,
        runtime: Some((runtime_dir, crate::runtime::GENERATION)),
        native,
        view,
        namespace,
    })
}

/// The environment's `PATH` with the resolved shell's directory appended,
/// or `None` when it already holds it.
fn path_ending_in_shell_dir(
    env: &std::collections::BTreeMap<String, String>,
    unset: &[String],
    shell: &Path,
) -> Option<String> {
    let dir = shell.parent()?.to_str()?;
    let path = env
        .get("PATH")
        .filter(|_| !unset.iter().any(|k| k == "PATH"))
        .filter(|p| !p.is_empty());
    match path {
        Some(path) if path.split(':').any(|entry| entry == dir) => None,
        Some(path) => Some(format!("{path}:{dir}")),
        None => Some(dir.to_owned()),
    }
}

/// The `PATH` the project's side of the environment amounts to, before
/// devcroft adds anything: the provider's (unless activation unset it),
/// then the tooling layer's entries (`crate::tooling::compose_path`), then
/// a `PATH` the manifest's `[env.vars]` sets, which has the last word as
/// every other `[env.vars]` key does. The same steps `up_process` applies
/// to the keeper's environment, computed early so the base-runtime record
/// and the keeper see one `PATH`.
pub(crate) fn project_path(
    env: &std::collections::BTreeMap<String, String>,
    unset: &[String],
    tools: Option<&[String]>,
    manifest: &Manifest,
) -> Option<String> {
    if let Some(path) = manifest.env.vars.get("PATH") {
        return Some(path.clone());
    }
    let provider = env
        .get("PATH")
        .filter(|_| !unset.iter().any(|k| k == "PATH"))
        .cloned();
    match tools {
        Some(entries) => Some(crate::tooling::compose_path(provider.as_deref(), entries)),
        None => provider,
    }
}

/// One warning when the project environment provides its own `brew`: it
/// comes first in `PATH`, so a session's `brew` reaches the project's, not
/// devcroft's (`add-brew-package-layer` D7). devcroft never shadows it.
fn warn_if_project_exports_brew(project: Option<&str>) {
    if let Some(found) = project_brew(project) {
        eprintln!(
            "devcroft: warning: the project environment provides its own brew ({}); \
             a session's `brew` runs it, not devcroft's (fallback: devcroft's brew \
             stays at its runtime path)",
            found.display()
        );
    }
}

/// The first `brew` executable in the project's `PATH` entries.
fn project_brew(project: Option<&str>) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    project
        .unwrap_or_default()
        .split(':')
        .filter(|e| !e.is_empty())
        .map(|e| Path::new(e).join("brew"))
        .find(|c| {
            std::fs::metadata(c).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
}

/// The sandbox's `PATH` (`add-own-userland` D3): the project's entries the
/// sandbox can reach, then the resolved shell's directory, then devcroft's
/// runtime, then nothing.
///
/// "Can reach" is "inside a resolved grant", the rule the view and the
/// backend already apply: an entry outside every grant is absent from a
/// Linux view and refused by Seatbelt, so keeping it only makes `command -v`
/// lie. That drops the host directories every provider's captured `PATH`
/// ends in (`/usr/local/bin:/usr/bin:/bin`), and keeps them where a
/// provider grants them (swift's declared `/usr/bin`). An entry that does
/// not exist yet is kept when it lies lexically inside a grant (a
/// project-local `bin/` a build creates later).
///
/// The shell's directory comes before the runtime's, so a provider's own
/// `sh`, then devcroft's shell, then devcroft's utilities is the order a
/// lookup meets them, and a project that declares its own coreutils keeps
/// them.
///
/// `personal` is the brew prefix's `bin` and `sbin` (`add-brew-package-layer`
/// D7): after the project's entries, so the project environment wins, and
/// before the shell's. They're granted by `brew:prefix`, so they need no
/// reachability check, and they exist from `up` so later installs appear in
/// running sessions.
pub(crate) fn sandbox_path(
    project: Option<&str>,
    personal: &[PathBuf],
    shell_dir: Option<&Path>,
    runtime_dir: Option<&Path>,
    grants: &[PathBuf],
) -> String {
    let reachable = |entry: &Path| {
        let canonical = entry.canonicalize().ok();
        grants
            .iter()
            .any(|g| canonical.as_deref().is_some_and(|c| c.starts_with(g)) || entry.starts_with(g))
    };
    let mut out: Vec<String> = Vec::new();
    for entry in project.unwrap_or_default().split(':') {
        if entry.is_empty() || out.iter().any(|e| e == entry) {
            continue;
        }
        if reachable(Path::new(entry)) {
            out.push(entry.to_owned());
        }
    }
    for dir in personal {
        if let Some(dir) = dir.to_str()
            && !out.iter().any(|e| e == dir)
        {
            out.push(dir.to_owned());
        }
    }
    for dir in [shell_dir, runtime_dir].into_iter().flatten() {
        if let Some(dir) = dir.to_str()
            && !out.iter().any(|e| e == dir)
        {
            out.push(dir.to_owned());
        }
    }
    out.join(":")
}

/// Everything the keeper reads from its environment, in the order it is
/// set. `up`'s keeper and a fleet agent's keeper both start from exactly
/// this, so the two cannot drift: the keeper's only inputs besides its fds
/// are these variables, and an input one caller sets and the other does not
/// is a keeper that behaves differently for no stated reason.
pub struct KeeperEnv<'a> {
    /// The provider's resolved environment.
    pub env: &'a std::collections::BTreeMap<String, String>,
    /// Keys activation removed, which must not reach the keeper.
    pub unset: &'a [String],
    pub plan: &'a policy::CapabilityPlan,
    pub shell: &'a Path,
    /// The sandbox name when services should start, `None` otherwise.
    pub services: Option<&'a str>,
    pub hooks: &'a [(&'static str, String)],
    pub project_root: &'a Path,
    pub sandbox_home: &'a Path,
    pub relay: Option<(u16, &'a Path)>,
}

impl KeeperEnv<'_> {
    /// The variables, in order; a later entry for the same key wins, as
    /// with `Command::env`.
    pub fn vars(&self) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
        let KeeperEnv {
            env,
            unset,
            plan,
            shell,
            services,
            hooks,
            project_root,
            sandbox_home,
            relay,
        } = self;
        // provider::Resolution's "unset" gap: without this filter, a key
        // activation explicitly removed would still leak into the keeper
        // from *this* process's own ambient environment (whoever's shell
        // ran `up`). `.envs(env)` can only add or override, never remove,
        // so a plain map has no way to represent "unset" at all.
        Vars::default()
            // devcroft's shell for whatever finds one by name: a `SHELL` lookup
            // (an agent's shell tool, `os.userInfo`-less runtimes) or `sh` on
            // `PATH` (npm's lifecycle scripts, `system(3)`-style spawners).
            // Measured (`add-agent-workload` 6.3): no closure declares `sh`,
            // and bash, finding no passwd entry inside, invents
            // `SHELL=/bin/sh`, a host path the view lacks; npm then failed
            // `spawn sh ENOENT`. `SHELL` comes first so the environment's own
            // wins; the shell's directory goes *last* on `PATH`, so whatever
            // the closure provides by the same name is found before it. No
            // grant: the shell's store path is already one (`crate::shell`).
            .env("SHELL", shell)
            .envs(env.iter().filter(|(key, _)| !unset.contains(key)))
            .envs(path_ending_in_shell_dir(env, unset, shell).map(|p| ("PATH", p)))
            // The keeper's very first action (task group 4): deserialize this
            // and self-restrict, before reading anything else from `env`.
            // Same trust boundary the SSH key material below already crosses
            // this way — the keeper cannot read this back off disk itself
            // once sandboxed (nothing under `policy::DEVCROFT_DATA_DIR` is
            // reachable to it, and by the time it *could* read a file, it
            // would already need to be restricted to know it's safe to).
            .env(
                "DEVCROFT_CAPABILITY_PLAN",
                serde_json::to_string(plan).expect("CapabilityPlan serialization is infallible"),
            )
            // The absolute shell `up` resolved out of this sandbox's closure
            // (`crate::shell`). The keeper starts SSH login sessions with it;
            // a bare `sh` would PATH-resolve to the host's, which the
            // compiled policy denies, and the failure surfaces only as
            // `shell request failed on channel 0`.
            .env("DEVCROFT_SHELL", shell)
            // Services are started by the *keeper*, not by `up`: `up` exits,
            // and a session whose client disconnects is escalated after
            // `connection::DEFAULT_GRACE_PERIOD`, so anything `up` started
            // over the control socket would die seconds later. The keeper
            // owns their lifetime, and its own startup is the moment.
            //
            // **That used to put services before hooks**, and this comment
            // used to cite `add-flox-services` design.md decision 4 as having
            // settled that ordering. It was right about the mechanism and
            // wrong about the consequence: `up` ran the hooks afterwards, so
            // nothing ordered the two at all — they raced, and the hook won by
            // ~9 ms. `fix-service-hook-ordering` moved the hooks into the
            // keeper, ahead of this, which is what makes the ordering real.
            .env(
                "DEVCROFT_START_SERVICES",
                if services.is_some() { "1" } else { "0" },
            )
            // The hooks the keeper runs **before** those services
            // (`fix-service-hook-ordering`). Carried as environment rather
            // than written to the state directory for the same reason the
            // SSH key material is: that directory is baseline-*denied* to
            // the keeper, so a file there is one it cannot read back.
            //
            // Absent means "no such hook", which is why `--skip-hooks`
            // needs no flag of its own — the caller simply passes none, and
            // the keeper's behaviour follows from what it was given rather
            // than from a second thing it has to be told and could
            // disagree about.
            .envs(hooks.iter().map(|(name, cmd)| {
                (
                    format!("DEVCROFT_HOOK_{}", name.to_uppercase()),
                    cmd.clone(),
                )
            }))
            // Which sandbox's artifact subdirectory to use. Service paths are
            // keyed on the sandbox name as well as the root, so that two
            // sandboxes sharing one project root do not overwrite each
            // other's config or fight over one supervisor socket.
            .env("DEVCROFT_SANDBOX_NAME", services.unwrap_or_default())
            // Absolute, not relative-to-cwd: the hardened tier's control
            // server runs host-side and dispatches through `runsc exec
            // --cwd`, which needs an absolute path. Same value here keeps
            // one code path in `start_services_if_requested`.
            .env("DEVCROFT_SERVICES_ROOT", project_root)
            // The sandbox's own `HOME` (`own-sandbox-environment` D4). Read and
            // removed in the keeper's prologue, then applied to its environment
            // *after* `self_restrict` — see `keeper_main` for why the ordering is
            // the whole trick.
            .env("DEVCROFT_SANDBOX_HOME", sandbox_home)
            // Set together or not at all — `keeper_main` reads them as a
            // pair, so a half-configured relay is not representable.
            .envs(
                relay
                    .as_ref()
                    .map(|(port, sock)| {
                        [
                            ("DEVCROFT_PROXY_RELAY_PORT".to_string(), port.to_string()),
                            (
                                "DEVCROFT_PROXY_SOCKET".to_string(),
                                sock.to_string_lossy().into_owned(),
                            ),
                        ]
                    })
                    .unwrap_or_default(),
            )
            .0
    }
}

/// Accumulates variables with `Command`'s `env`/`envs` shape, so the
/// keeper's environment reads the same as when it was built on the
/// `Command` directly.
#[derive(Default)]
struct Vars(Vec<(std::ffi::OsString, std::ffi::OsString)>);

impl Vars {
    fn env(mut self, key: impl AsRef<std::ffi::OsStr>, value: impl AsRef<std::ffi::OsStr>) -> Self {
        self.0
            .push((key.as_ref().to_owned(), value.as_ref().to_owned()));
        self
    }

    fn envs<K, V>(mut self, vars: impl IntoIterator<Item = (K, V)>) -> Self
    where
        K: AsRef<std::ffi::OsStr>,
        V: AsRef<std::ffi::OsStr>,
    {
        for (key, value) in vars {
            self = self.env(key, value);
        }
        self
    }
}

/// The ssh server's fd and key material `spawn_keeper` hands the keeper,
/// bundled to keep that call under clippy's argument-count lint —  see
/// its call site for why the key material can't just be a file the
/// keeper reads back itself.
struct SshHandoff<'a> {
    listener: &'a UnixListener,
    host_key_pem: &'a str,
    authorized_key_pem: &'a str,
}

/// A pipe's read end holding the keeper's SSH key material, `host` and
/// `authorized` separated by a NUL, its write end already closed. The keeper
/// reads it once, before it starts anything (`keeper_main`). Both ends are
/// close-on-exec here; the spawn clears the flag in the keeper alone.
pub fn ssh_key_pipe(host: &str, authorized: &str) -> io::Result<std::os::fd::OwnedFd> {
    let (read, write) = pipe()?;
    // A few kilobytes at most, inside any pipe's buffer, so this can't block.
    let mut write = std::fs::File::from(write);
    std::io::Write::write_all(&mut write, host.as_bytes())?;
    std::io::Write::write_all(&mut write, b"\0")?;
    std::io::Write::write_all(&mut write, authorized.as_bytes())?;
    Ok(read)
}

/// Execs the keeper binary directly — no `nono wrap` prefix
/// (`use-nono-library`; lifecycle spec: "The keeper restricts itself with
/// no intermediate process"). The keeper applies `plan` to itself as its
/// first action in `__keeper` mode, right after reconstructing the
/// listener fds and before anything else runs — see `keeper_main`'s own
/// doc comment for why that ordering is non-negotiable.
#[allow(clippy::too_many_arguments)]
fn spawn_keeper(
    exe: &Path,
    listener: &UnixListener,
    paths: &StatePaths,
    project_root: &Path,
    env: &std::collections::BTreeMap<String, String>,
    unset: &[String],
    sandbox_home: &Path,
    plan: &policy::CapabilityPlan,
    ssh: SshHandoff,
    services: Option<&str>,
    shell: &Path,
    isolate_filesystem: bool,
    isolate_network: bool,
    relay: Option<(u16, PathBuf)>,
    mount_grants: &[policy::ResolvedGrant],
    proxy_socket_for_view: Option<&Path>,
    hooks: &[(&'static str, String)],
    provisioned: Option<&crate::keeper::EnvOverlay>,
    own_procfs: bool,
    identity: Option<&crate::fleet::mount::Identity>,
    runtime_view: &crate::runtime::namespace::RuntimeView,
) -> io::Result<libc::pid_t> {
    // The pivot-root scratch directory (`StatePaths::mount_root`'s own
    // doc) must exist and be empty before `pre_exec` runs — created here,
    // host-side, rather than inside the forked child, so a failure to
    // create it surfaces as an ordinary `io::Error` from this function
    // rather than as an opaque `pre_exec`/`spawn` failure. Skipped
    // entirely when mount isolation is degraded (macOS today, per
    // `up_process`'s own platform split): nothing will ever pivot into
    // it, so creating it would just be a stray empty directory.
    if isolate_filesystem {
        let _ = std::fs::remove_dir_all(&paths.mount_root);
        std::fs::create_dir_all(&paths.mount_root)?;
    }
    let mount_root = paths.mount_root.clone();
    let mount_grants = mount_grants.to_vec();
    let proxy_socket_for_view = proxy_socket_for_view.map(Path::to_path_buf);
    let project_root_owned = project_root.to_path_buf();

    // Truncate the previous run's log, then reopen with `O_APPEND`.
    //
    // **`up` is no longer one of this file's writers**
    // (`fix-service-hook-ordering`): hook output used to be appended here
    // from this side, and now reaches the same file as the keeper's own
    // stdout, because the keeper runs the hooks. `O_APPEND` still earns
    // its place — the keeper writes hook output through `stdout` and its
    // own spawn/exit records through `stderr`, two descriptors onto one
    // file — and without it each would carry its own offset and overwrite
    // the other, silently
    // eating exactly the output the spec requires to be there.
    // Truncated once by `up_process`, before the provisioning process (if
    // any) writes the activation script's output here; appended from then.
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&paths.log)?;

    let mut cmd = Command::new(exe);
    cmd.arg("__keeper")
        .arg(listener.as_raw_fd().to_string())
        .arg(ssh.listener.as_raw_fd().to_string())
        .current_dir(project_root)
        // **The keeper starts from nothing.** Without this it inherits the
        // environment of whoever's shell ran `up` — measured at 180 variables
        // reaching a sandbox, 101 of them byte-identical to that shell,
        // including live tokens and socket paths belonging to unrelated tools
        // (`own-sandbox-environment`).
        //
        // The right environment was already being computed and then buried:
        // every provider runs activation under `capture::canonical_base_env`
        // with `.env_clear()`, precisely so the result depends on the manifest
        // and lockfile rather than on the operator. `resolution.env` is that
        // result. Inheriting on top of it discarded the guarantee one layer
        // below.
        //
        // Everything the keeper itself reads is set by `KeeperEnv` or comes
        // from `env`; nothing is left to inheritance.
        .env_clear()
        .envs(
            KeeperEnv {
                env,
                unset,
                plan,
                shell,
                services,
                hooks,
                project_root,
                sandbox_home,
                relay: relay.as_ref().map(|(port, sock)| (*port, sock.as_path())),
            }
            .vars(),
        )
        // Inherited by every process the sandbox starts, so `down` can find
        // one that left its session's process group (`stray`).
        .env(super::stray::MARK_VAR, super::stray::mark(&paths.root))
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    // SAFETY: setsid() only touches this (freshly forked, single-
    // threaded) child's own session/process-group state. Detaching from
    // the supervisor's controlling terminal is what lets the keeper
    // outlive `up`'s own process and the invoking shell. The mount/
    // network namespace calls below are the same raw `unshare`/`mount`/
    // `ioctl` primitives `tests/fleet_netns.rs` and `tests/fleet_mount.rs`
    // already exercise live, safe in a freshly forked, single-threaded,
    // not-yet-exec'd child for the same reason `setsid` is.
    //
    // **Order is load-bearing, not just "the order these were added
    // in" (unlike the netns-only version this replaced).** `fleet::mount::
    // enter_mount_namespace_with_network` must run before
    // `make_propagation_private` (there is nothing to make private
    // until the namespace exists) and before `construct_view` (which
    // needs both the namespace and private propagation — design.md M1).
    // `bring_loopback_up` needs the network namespace but nothing
    // mount-related, so it can run any time after the first call;
    // kept together with the netns half of this closure for locality.
    // `construct_view` runs last: it `pivot_root`s, after which this
    // process's view of the filesystem is the sandbox's own — nothing
    // after it may assume the host's paths still resolve.
    //
    // **`construct_view` ends by `chdir("/")`, and this closure chdirs
    // back to `project_root` immediately after — not a redundant step.**
    // `Command`'s own `current_dir(project_root)` above runs *before*
    // any `pre_exec` closure (std's own child setup order: cwd, then
    // stdio, then the caller's closures), so without this, the keeper
    // would start in `/` — still the mount view's `/`, but not the
    // project root the rest of `up` assumes it starts in. Bind-mounted
    // at the identical absolute path it has on the host (`construct_view`
    // never remaps paths), so the same string that worked before
    // `pivot_root` still resolves correctly after it.
    //
    // Spiked separately before wiring the network half in originally:
    // `unshare(CLONE_NEWUSER)` changes what this process's own uid/gid
    // read back as *from inside* the new namespace, but does not change
    // the credentials the kernel actually checks file access against —
    // confirmed live, not assumed, and still true with mount isolation
    // layered on top (`fleet::mount::enter_mount_namespace`'s own doc
    // makes the identical point for its uid/gid mapping).
    if let Some(overlay) = provisioned {
        // The activation script already ran, in its own process under the
        // provisioning policy (`run_provisioning`): the keeper adopts what
        // it exported rather than running it again. After `env_clear`
        // above, which would otherwise drop it. As data `up` read from a
        // pipe it held, never from a file the sandbox can write.
        cmd.env("DEVCROFT_ACTIVATION_PROVISIONED", "1");
        cmd.env(
            ACTIVATION_OVERLAY_ENV,
            serde_json::to_string(overlay).expect("EnvOverlay serializes"),
        );
    }
    // The SSH keys, on a pipe rather than in the environment: on macOS a
    // process can read another's initial environment (`KERN_PROCARGS2`),
    // and removing a variable after exec doesn't change it. Measured: a
    // session read `BEGIN OPENSSH PRIVATE KEY` out of the keeper's.
    let keys = ssh_key_pipe(ssh.host_key_pem, ssh.authorized_key_pem)?;
    let confinement = Confinement {
        isolate_filesystem,
        isolate_network,
        require_route_less: plan.network_loopback_any,
        mount_root,
        mount_grants,
        proxy_socket_for_view,
        project_root: project_root_owned,
        identity: identity.cloned(),
        runtime_view: runtime_view.clone(),
    };
    #[cfg(not(target_os = "linux"))]
    if own_procfs {
        return Err(io::Error::other("a private procfs requires Linux"));
    }
    #[cfg(target_os = "linux")]
    if own_procfs {
        // The two listeners move to the helper's inherited range, so the
        // keeper is told where they landed rather than where they were.
        let first = crate::fleet::init::FIRST_INHERITED_FD;
        let agent = spawn_through_init(
            exe,
            &cmd,
            vec![
                "__keeper".to_owned(),
                first.to_string(),
                (first + 1).to_string(),
                (first + 2).to_string(),
            ],
            plan,
            &confinement,
            relay.as_ref().map(|(port, _)| *port),
            log_for(paths)?,
            vec![
                dup_fd(listener.as_raw_fd())?,
                dup_fd(ssh.listener.as_raw_fd())?,
                keys,
            ],
        )?;
        // PID 1's host pid: `down` signals it, and it forwards the signal to
        // the keeper; its exit ends everything in the namespace.
        return Ok(agent.pid() as libc::pid_t);
    }
    // Inherited by the keeper alone: the flag is cleared in the forked
    // child, never in this process (see the comment at the listeners'
    // creation in `up_process`).
    cmd.arg(keys.as_raw_fd().to_string());
    pass_fds(
        &mut cmd,
        &[
            listener.as_raw_fd(),
            ssh.listener.as_raw_fd(),
            keys.as_raw_fd(),
        ],
    );
    confine_on_exec(&mut cmd, confinement);

    let child = cmd.spawn()?;
    let pid = child.id() as libc::pid_t;
    // Detach: `up` is a one-shot command, not the keeper's supervisor for
    // its whole lifetime. Not calling `.wait()` lets the keeper outlive
    // this process; once `up` exits, the OS reparents it to init, which
    // reaps it same as any other orphaned daemon.
    std::mem::forget(child);
    Ok(pid)
}

/// Runs the provider's activation script in its own sandboxed process under
/// the provisioning policy, and waits for it (`sandbox-provisioning` P2).
///
/// The keeper used to run it, under the **runtime** policy, so a hook that
/// needed a registry got it only from the runtime allowlist, and then every
/// session kept reaching it. Here it gets `[provisioning.network]` alone,
/// through a proxy of its own that is stopped when it exits, and the same
/// filesystem and confinement as the keeper. Its exports are left where the
/// keeper reads them (`hooks::ActivationCapture`), and a failure reads like a
/// failing hook always has, from the line the hook runner writes to the log.
#[allow(clippy::too_many_arguments)]
fn run_provisioning(
    exe: &Path,
    paths: &StatePaths,
    project_root: &Path,
    env: &std::collections::BTreeMap<String, String>,
    unset: &[String],
    sandbox_home: &Path,
    compiled: &policy::CompiledPolicy,
    allow: &[String],
    shell: &Path,
    isolate_filesystem: bool,
    isolate_network: bool,
    mount_grants: &[policy::ResolvedGrant],
    script: &str,
    own_procfs: bool,
    identity: Option<&crate::fleet::mount::Identity>,
    runtime_view: &crate::runtime::namespace::RuntimeView,
) -> Result<crate::keeper::EnvOverlay, UpError> {
    let socket = paths.root.join("provision-proxy.sock");
    let proxy = if allow.is_empty() {
        None
    } else {
        let (pid, port, token) = crate::proxy::spawn_at(
            exe,
            &socket,
            &paths.root.join("provision-egress.log"),
            allow,
            // Never brokered: provisioning is not a session, and a hook
            // that needs a credential is the project's own concern.
            &[],
            |_| Ok(()),
        )
        .map_err(|e| UpError::Keeper(format!("starting the provisioning proxy: {e}")))?;
        Some((pid, port, token))
    };
    let mut provisioning = compiled.for_provisioning(allow);
    if let Some((_, port, _)) = &proxy {
        provisioning = provisioning.with_proxy_port(*port);
    }
    let plan = provisioning.to_capability_plan();

    // The runtime's proxy variables point at a proxy this process may not
    // use; its own replace them, or nothing does.
    let mut env = env.clone();
    for (key, _) in crate::proxy::client_env(0, "") {
        env.remove(&key);
    }
    if let Some((_, port, token)) = &proxy {
        // As the runtime's: through the relay, the bridge presents it.
        let token = if isolate_network { "" } else { token.as_str() };
        env.extend(crate::proxy::client_env(*port, token));
    }
    let relay = isolate_network
        .then(|| proxy.as_ref().map(|(_, port, _)| (*port, socket.clone())))
        .flatten();

    if isolate_filesystem {
        let _ = std::fs::remove_dir_all(&paths.mount_root);
        std::fs::create_dir_all(&paths.mount_root)?;
    }
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&paths.log)?;
    let hooks = [("activation", script.to_owned())];
    // What the script exported comes back on this pipe, written by devcroft's
    // own code in the provisioning process after the script has finished;
    // the script never holds the write end (`provision_main`). Read on a
    // thread, so an environment larger than the pipe's buffer cannot block
    // the writer while this waits for it to exit.
    let (exports, exports_w) = pipe()?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        std::io::Read::read_to_end(&mut std::fs::File::from(exports), &mut buf).map(|_| buf)
    });
    let mut cmd = Command::new(exe);
    cmd.arg("__provision")
        .current_dir(project_root)
        .env_clear()
        .envs(
            KeeperEnv {
                env: &env,
                unset,
                plan: &plan,
                shell,
                services: None,
                hooks: &hooks,
                project_root,
                sandbox_home,
                relay: relay.as_ref().map(|(port, sock)| (*port, sock.as_path())),
            }
            .vars(),
        )
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    let confinement = Confinement {
        isolate_filesystem,
        isolate_network,
        // The provisioning policy never carries `network.loopback = "any"`
        // (`CompiledPolicy::for_provisioning`), so there is nothing to
        // re-verify for it.
        require_route_less: false,
        mount_root: paths.mount_root.clone(),
        mount_grants: mount_grants.to_vec(),
        proxy_socket_for_view: relay.as_ref().map(|(_, sock)| sock.clone()),
        project_root: project_root.to_path_buf(),
        identity: identity.cloned(),
        runtime_view: runtime_view.clone(),
    };
    let status = if own_procfs {
        #[cfg(target_os = "linux")]
        {
            // It lands first in the helper's inherited range.
            cmd.env(
                ACTIVATION_FD_ENV,
                crate::fleet::init::FIRST_INHERITED_FD.to_string(),
            );
            log_for(paths).and_then(|log| {
                spawn_through_init(
                    exe,
                    &cmd,
                    vec!["__provision".to_owned()],
                    &plan,
                    &confinement,
                    relay.as_ref().map(|(port, _)| *port),
                    log,
                    vec![exports_w],
                )
                .and_then(crate::fleet::init::Agent::wait)
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            drop(exports_w);
            Err(io::Error::other("a private procfs requires Linux"))
        }
    } else {
        cmd.env(ACTIVATION_FD_ENV, exports_w.as_raw_fd().to_string());
        pass_fds(&mut cmd, &[exports_w.as_raw_fd()]);
        confine_on_exec(&mut cmd, confinement);
        let status = cmd.status();
        drop(exports_w);
        status
    };
    // Every write end is closed once the process has exited, so this ends.
    let exported = reader
        .join()
        .map_err(|_| UpError::Keeper("reading what the activation script exported".into()))?
        .map_err(|e| {
            UpError::Keeper(format!("reading what the activation script exported: {e}"))
        })?;

    if let Some((pid, _, _)) = &proxy {
        // SAFETY: signalling and reaping our own child.
        unsafe {
            libc::kill(*pid, libc::SIGTERM);
            libc::waitpid(*pid, std::ptr::null_mut(), 0);
        }
        let _ = std::fs::remove_file(&socket);
    }
    let status =
        status.map_err(|e| UpError::Keeper(format!("starting the provisioning process: {e}")))?;
    if status.success() {
        // Nothing on the pipe is a script with no capture; anything else is
        // the overlay, or not what this binary writes.
        if exported.is_empty() {
            return Ok(crate::keeper::EnvOverlay::default());
        }
        return serde_json::from_slice(&exported).map_err(|e| {
            UpError::Keeper(format!(
                "what the activation script exported came back malformed: {e}"
            ))
        });
    }
    let failure = keeper_failure_reason(&paths.log).unwrap_or_else(|| {
        format!("the activation script's provisioning process exited with {status}")
    });
    // Whether the policy refused it something, from what it printed and what
    // its proxy refused (`attribution`'s comment has why both, and why the
    // policy is the judge). The log was truncated before this process, so it
    // is this run's; the proxy log only when a proxy ran this time.
    let output = attribution::script_output(&std::fs::read_to_string(&paths.log)?);
    let egress = proxy
        .is_some()
        .then(|| std::fs::read_to_string(paths.root.join("provision-egress.log")).ok())
        .flatten();
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let denials = attribution::denials(
        attribution::Context::Provisioning,
        &output,
        egress.as_deref(),
        &provisioning,
        &attribution::Roots {
            project: project_root,
            home: home.as_deref(),
        },
        &|p| p.symlink_metadata().is_ok(),
    );
    Err(UpError::Provider(ProviderError::Provisioning(
        attribution::explain(
            attribution::Context::Provisioning,
            &failure,
            &denials,
            &output,
            &compiled.sandbox_name,
        ),
    )))
}

/// `add-up-pid-namespace`: start what `cmd` describes (its environment;
/// `args` in place of its arguments) as the child of a PID 1 of its own,
/// through fleet's init helper, which builds the view with a fresh procfs,
/// applies `plan` to itself, and then starts the command. Design D1 has why
/// the keeper cannot simply unshare the namespace itself; D2 why this is
/// fleet's helper rather than a second one.
#[allow(clippy::too_many_arguments)]
#[cfg(target_os = "linux")]
fn spawn_through_init(
    exe: &Path,
    cmd: &Command,
    args: Vec<String>,
    plan: &policy::CapabilityPlan,
    c: &Confinement,
    relay_port: Option<u16>,
    log: std::fs::File,
    inherit: Vec<std::os::fd::OwnedFd>,
) -> io::Result<crate::fleet::init::Agent> {
    let text = |s: &std::ffi::OsStr| {
        s.to_str().map(str::to_owned).ok_or_else(|| {
            io::Error::other(format!(
                "{s:?} is not UTF-8, which the init helper requires"
            ))
        })
    };
    let env = cmd
        .get_envs()
        .filter_map(|(k, v)| v.map(|v| (k, v)))
        .map(|(k, v)| Ok((text(k)?, text(v)?)))
        .collect::<io::Result<Vec<_>>>()?;
    let mut command = vec![text(exe.as_os_str())?];
    command.extend(args);
    let spec = crate::fleet::init::AgentSpec {
        command,
        env,
        cwd: Some(c.project_root.clone()),
        // An `up` sandbox has always seen the host's name (D2).
        hostname: host_name(),
        plan: plan.clone(),
        project_root: c.project_root.clone(),
        relay_port,
        view: Some(crate::fleet::init::View {
            root: c.mount_root.clone(),
            proxy_socket: c.proxy_socket_for_view.clone(),
            workspace: None,
            identity: c.identity.clone(),
            runtime: c.runtime_view.clone(),
        }),
        timeout_secs: None,
        host_network: !c.isolate_network,
    };
    let stdio = crate::fleet::init::Stdio {
        stdout: Some(log.try_clone()?.into()),
        stderr: Some(log.into()),
        inherit,
        lifeline: None,
        report: None,
    };
    crate::fleet::init::spawn_in(exe, None, &spec, stdio)
}

/// The log `up`'s sandboxed processes write to, appended.
#[cfg(target_os = "linux")]
fn log_for(paths: &StatePaths) -> io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&paths.log)
}

#[cfg(target_os = "linux")]
fn dup_fd(fd: RawFd) -> io::Result<std::os::fd::OwnedFd> {
    // SAFETY: borrowing an fd this process holds open for the call.
    unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) }.try_clone_to_owned()
}

/// This host's name, for a UTS namespace that should not look like one.
fn host_name() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: a valid buffer and its length.
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } != 0 {
        return "localhost".to_owned();
    }
    let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

/// `network.loopback = "any"` is a grant on the sandbox's *own* loopback, so
/// it is refused, never degraded, wherever there is none to give
/// (`allow-loopback-ephemeral-ports` design.md L3). With `default = "allow"`
/// it never parses. Here: macOS, which has no network namespace and whose
/// Seatbelt `localhost:*` would reach every host loopback service, and a
/// Linux host whose `fleet::netns::probe` fails, where `up` would otherwise
/// degrade onto the host's loopback with a warning.
fn refuse_loopback_any_without_own_namespace(
    manifest: &Manifest,
    netns_available: impl FnOnce() -> bool,
) -> Result<(), UpError> {
    if manifest.network.loopback != crate::config::NetworkLoopback::Any {
        return Ok(());
    }
    if !cfg!(target_os = "linux") {
        return Err(UpError::Backend(
            "network.loopback = \"any\" is not supported on this platform: it has no \
             per-sandbox loopback, so the grant would reach every service listening on \
             the host's loopback rather than only the sandbox's own ports (Linux only; see \
             docs/known-gaps.md)"
                .to_string(),
        ));
    }
    if netns_available() {
        return Ok(());
    }
    Err(UpError::Backend(
        "network.loopback = \"any\" needs a network namespace of the sandbox's own, \
         and this host cannot create unprivileged network namespaces; without one the \
         grant would cover the host's loopback (see `devcroft doctor`)"
            .to_string(),
    ))
}

/// Where a sandboxed process `up` spawns is confined before it execs: its
/// own mount namespace and view, and its network namespace, when the host
/// has them (`spawn_keeper`'s comments give the order and why it matters).
/// Shared by the keeper, the provisioning process and the materialization
/// process (`super::materialize`), which differ only in
/// the plan they apply to themselves after exec.
pub(crate) struct Confinement {
    pub(crate) isolate_filesystem: bool,
    pub(crate) isolate_network: bool,
    /// `network.loopback = "any"`: refuse to exec unless the new network
    /// namespace has no route out (`allow-loopback-ephemeral-ports` L3),
    /// since that is the only boundary such a sandbox has on TCP.
    pub(crate) require_route_less: bool,
    pub(crate) mount_root: PathBuf,
    pub(crate) mount_grants: Vec<policy::ResolvedGrant>,
    pub(crate) proxy_socket_for_view: Option<PathBuf>,
    pub(crate) project_root: PathBuf,
    pub(crate) identity: Option<crate::fleet::mount::Identity>,
    pub(crate) runtime_view: crate::runtime::namespace::RuntimeView,
}

pub(crate) fn confine_on_exec(cmd: &mut Command, c: Confinement) {
    let Confinement {
        isolate_filesystem,
        isolate_network,
        require_route_less,
        mount_root,
        mount_grants,
        proxy_socket_for_view,
        project_root: project_root_owned,
        identity,
        runtime_view,
    } = c;
    unsafe {
        cmd.pre_exec(move || {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            // `isolate_network` can only be `true` here when
            // `isolate_filesystem` is too — network namespaces are as
            // Linux-only as mount namespaces (`fleet::netns`'s own
            // `#[cfg(not(target_os = "linux"))]` stub), and `up_process`
            // only ever sets it once mount isolation's own platform
            // check already passed. So this is not two independent
            // conditions to reconcile: when mount isolation is degraded
            // (macOS today), nothing here runs at all, and the keeper
            // execs under plain Landlock/Seatbelt — the exact boundary
            // every sandbox had before `add-mount-isolation` existed.
            if isolate_filesystem {
                crate::fleet::mount::enter_mount_namespace_with_network(isolate_network)?;
                if isolate_network {
                    crate::fleet::netns::bring_loopback_up()?;
                }
                // Read before the view replaces `/proc`: `/proc/self/net`
                // follows the reading process's network namespace.
                if require_route_less {
                    if !isolate_network {
                        return Err(io::Error::other(
                            "network.loopback = \"any\" requires the sandbox's own network \
                             namespace, and this spawn has none",
                        ));
                    }
                    if let Some(route) = crate::fleet::netns::route_out()? {
                        return Err(io::Error::other(format!(
                            "network.loopback = \"any\" requires a network namespace with \
                             no route out, and this one has one ({route})"
                        )));
                    }
                }
                crate::fleet::mount::make_propagation_private()?;
                crate::fleet::mount::construct_view(
                    &mount_root,
                    &mount_grants,
                    proxy_socket_for_view.as_deref(),
                    // No PID namespace here, so a fresh procfs would be the
                    // host's anyway; see `ProcMount::HostBind`.
                    crate::fleet::mount::ProcMount::HostBind,
                    None,
                    identity.as_ref(),
                    &runtime_view,
                )?;
                crate::fleet::mount::become_sandbox_user(
                    identity.as_ref().map(|i| (i.uid, i.gid)),
                )?;
                std::env::set_current_dir(&project_root_owned)?;
            }
            Ok(())
        });
    }
}

/// Once, at `up`: the `PATH` entries the activation script exported that
/// the sandbox cannot read (`sandbox-provisioning` task 23). The policy was
/// compiled before the script ran and nothing it exports can widen it, so
/// a directory it adds outside the grants is on every session's `PATH` and
/// finds nothing there: silently, unless this says so. Judged by the policy
/// (`why_resolved`), so a directory in the project, or in the sandbox's own
/// home, which is in the project, never draws it. Only what the script
/// added, against `before`: a provider's own `PATH` ends in host
/// directories the policy does not grant, which is no news from the script.
fn warn_unreachable_exported_path(
    overlay: &crate::keeper::EnvOverlay,
    before: Option<&str>,
    compiled: &policy::CompiledPolicy,
    project_root: &Path,
) {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let unreachable =
        unreachable_exported_path(overlay, before, compiled, project_root, home.as_deref());
    if unreachable.is_empty() {
        return;
    }
    eprintln!(
        "devcroft: warning: the activation script put {} on PATH, which the policy does \
         not grant, so sessions find nothing there (fallback: the entry stays on PATH and is \
         skipped; provide those commands through the environment itself)",
        unreachable.join(", ")
    );
}

/// [`warn_unreachable_exported_path`]'s decision, apart from its printing.
fn unreachable_exported_path<'a>(
    overlay: &'a crate::keeper::EnvOverlay,
    before: Option<&str>,
    compiled: &policy::CompiledPolicy,
    project_root: &Path,
    home: Option<&Path>,
) -> Vec<&'a str> {
    let Some(path) = overlay.set.get("PATH") else {
        return Vec::new();
    };
    path.split(':')
        .filter(|dir| dir.starts_with('/'))
        .filter(|dir| !before.is_some_and(|b| b.split(':').any(|d| d == *dir)))
        .filter(|dir| {
            !policy::why_resolved(
                compiled,
                Path::new(dir),
                project_root,
                home,
                policy::Op::Read,
            )
            .allowed
        })
        .collect()
}

/// Whether the provisioning process can have a network namespace of its own,
/// for a sandbox whose runtime asked for none; when it cannot, the one
/// warning that says what is lost (`sandbox-provisioning` task 19). A
/// runtime that asked and could not has warned already, for the same cause.
fn provisioning_network_isolation(exe: &Path) -> bool {
    if matches!(crate::fleet::netns::probe(exe), Ok(true)) {
        return true;
    }
    // Seatbelt's outbound deny covers UDP (`warn_network_isolation_degraded`
    // has the measurement), so on macOS nothing is lost.
    if !cfg!(target_os = "macos") {
        eprintln!(
            "devcroft: warning: provisioning's network isolation is degraded on this host: \
             unprivileged network namespaces are unavailable (fallback: the activation \
             script's network is denied for TCP, outside its proxy, but not for UDP, which \
             Landlock does not mediate)"
        );
    }
    false
}

/// `up`'s refusal of a grant that hands package-manager authority to the
/// sandbox. The profile is misconfigured, which is the user's to fix — not a
/// provider that cannot be confined — and the message says which.
fn refuse_package_manager_authority(grants: &[policy::ResolvedGrant]) -> Result<(), UpError> {
    use policy::PackageManagerAuthority as Authority;
    let (grant, what) = match policy::package_manager_authority(grants) {
        None => return Ok(()),
        Some(Authority::DaemonSocket { grant }) => (
            grant,
            format!(
                "would put the Nix daemon socket ({}) in the sandbox",
                crate::provider::NIX_DAEMON_SOCKET
            ),
        ),
        Some(Authority::WritableStore { grant }) => (
            grant,
            "makes the Nix store writable from the sandbox".into(),
        ),
    };
    Err(UpError::Policy(format!(
        "a grant of {} {what}, and with it to the provider's activation script, which is \
         project code: authority over the store every environment on this host reads from. \
         Neither provisioning nor a session is ever given that. This is the manifest's to \
         fix, not a limit of the provider: remove the grant (or make the store read-only), \
         and declare what the project needs in its environment, which is materialized \
         before any project code runs",
        grant.display()
    )))
}

/// The binary to re-exec as the keeper. Normally `current_exe()`, but that
/// resolves to whatever process is *currently running* — inside a `cargo
/// test` unit test that's the libtest harness binary, not `devcroft`,
/// which would otherwise get `__keeper <fd>` handed to it as bogus test
/// filter arguments. `DEVCROFT_KEEPER_EXE` lets the integration test
/// (`tests/lifecycle_up.rs`, via `CARGO_BIN_EXE_devcroft`) point this at
/// the real built binary instead; production code never sets it.
pub(crate) fn keeper_exe() -> io::Result<PathBuf> {
    if let Ok(path) = std::env::var("DEVCROFT_KEEPER_EXE") {
        return Ok(PathBuf::from(path));
    }
    std::env::current_exe()
}

/// Waits for the keeper to accept connections — and, since
/// `fix-service-hook-ordering`, this is also what waits for the hooks,
/// because the keeper runs them before its accept loop.
///
/// **Checking whether the keeper is still alive is what makes that
/// bearable.** Without it a failing hook shows up as the full
/// `KEEPER_START_TIMEOUT` elapsing followed by "timed out", which names
/// nothing and blames the wrong thing. The pid is already in hand
/// (`spawn_keeper` returns it, and it is in the pidfile), so the cost is
/// one `kill(pid, 0)` per poll of a loop that already runs.
///
/// The *reason* comes out of the keeper's log, because that is the only
/// channel it has: the state directory is baseline-denied to the keeper,
/// so it cannot leave a status file, but `up` handed it this log as its
/// stdout/stderr and `up` is unrestricted host-side code that can read
/// it back. See `hooks::KEEPER_HOOK_FAILURE_PREFIX`.
fn wait_until_responsive(
    paths: &StatePaths,
    timeout: Duration,
    keeper_pid: libc::pid_t,
) -> io::Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        if keeper_answers(&paths.socket) {
            return Ok(());
        }
        if !keeper_alive(keeper_pid) {
            // Race worth naming: the keeper can die *after* a successful
            // connect above, in which case we already returned. This
            // branch is only reached while the socket is still refusing,
            // which is exactly the window the hooks run in.
            return Err(io::Error::other(match keeper_failure_reason(&paths.log) {
                Some(reason) => reason,
                None => "the keeper exited during startup; see `devcroft logs`".to_string(),
            }));
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out waiting for the keeper's control socket to accept connections",
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Waits, briefly and non-fatally, for the service supervisor to bind its
/// socket.
///
/// Non-fatal on purpose: a supervisor that never appears is a real
/// problem, but it is not one `up` should turn into a failed sandbox —
/// the services spec keeps service health off the sandbox-availability
/// path, and `status` reports an unreachable supervisor in its own words.
/// All this removes is the window where `up` has returned and the socket
/// has not yet appeared, which made an otherwise healthy sandbox look
/// broken to anything that looked immediately.
///
/// Existence, not a connection: process-compose binds the socket before
/// it accepts, and `status` does its own connect afterwards. Waiting for
/// a successful connect here would duplicate that and could block on a
/// supervisor mid-startup.
fn wait_for_supervisor(socket: &Path) {
    const BUDGET: Duration = Duration::from_secs(5);
    let deadline = Instant::now() + BUDGET;
    while !socket.exists() {
        if Instant::now() >= deadline {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A **round trip**, not a connect.
///
/// `up` binds the control socket itself, before the keeper exists
/// (CLAUDE.md's listener-before-restriction ordering), so it is listening
/// from that moment and `UnixStream::connect` succeeds into the kernel's
/// backlog whether or not anyone is accepting. The previous version of
/// this function tested exactly that and so returned almost immediately,
/// every time — it could only ever have caught a missing socket file.
///
/// That was harmless while `up` did everything after it. It stopped being
/// harmless when the keeper took over the hooks
/// (`fix-service-hook-ordering`): a failing hook let `up` sail past this
/// check and report success. So readiness is now a `Query` that has to be
/// answered, which the keeper cannot do until it reaches its accept
/// loop — after the hooks, after services.
pub(crate) fn keeper_answers(socket: &Path) -> bool {
    let Ok(mut stream) = UnixStream::connect(socket) else {
        return false;
    };
    // Bounded so a keeper wedged mid-startup cannot hang `up` forever;
    // the outer loop's deadline is the real budget.
    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
    if crate::keeper::protocol::write_frame(&mut stream, &crate::keeper::protocol::Frame::Query)
        .is_err()
    {
        return false;
    }
    matches!(
        crate::keeper::protocol::read_frame(&mut stream),
        Ok(crate::keeper::protocol::Frame::QueryResult(_))
    )
}

/// Whether the keeper is still running, by `waitpid(WNOHANG)`.
///
/// **Not `kill(pid, 0)`, and the difference is the whole function.** The
/// keeper is a direct child of `up` whose `Child` is deliberately
/// forgotten so it can outlive this process (`spawn_keeper`). A child
/// that exits while its parent is still alive and has not reaped it is a
/// **zombie** — and a zombie's pid still exists, so `kill(pid, 0)`
/// succeeds and reports it alive. That was measured, not reasoned about:
/// the first version of this used signal 0, and a deliberately failing
/// hook produced the full `KEEPER_START_TIMEOUT` and a "timed out"
/// message instead of the hook's name.
///
/// Reaping here is correct rather than merely convenient: a keeper that
/// exits during startup is one `up` is about to report as a failure, and
/// leaving its zombie for init is worse than collecting it. A keeper that
/// is *running* yields 0 from `waitpid` and is untouched, so the detach
/// this function is checking on is not disturbed by checking on it.
fn keeper_alive(pid: libc::pid_t) -> bool {
    let mut status: libc::c_int = 0;
    // 0: still running. pid: exited, and now reaped. -1: not our child
    // (`ECHILD`) — impossible here, and treated as alive rather than
    // guessed about, since the timeout is the backstop either way.
    let reaped = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
    reaped != pid
}

/// The last hook-failure line the keeper wrote, if it wrote one.
///
/// Reads the whole log rather than seeking: it was truncated at this
/// `up`'s start (`spawn_keeper`), so it holds this run only and is small.
pub(crate) fn keeper_failure_reason(log: &Path) -> Option<String> {
    let text = std::fs::read_to_string(log).ok()?;
    text.lines()
        .rev()
        .find_map(|l| l.strip_prefix(hooks::KEEPER_HOOK_FAILURE_PREFIX))
        .map(str::to_string)
}

/// What the manifest adds to the provider's environment, in `up`'s order:
/// `[env.vars]`, then `[env] forward`. Shared with fleet, which applies it
/// to each agent; before that, an agent started from the same manifest as a
/// sandbox silently had neither.
pub(crate) fn apply_manifest_env(
    manifest: &Manifest,
    env: &mut std::collections::BTreeMap<String, String>,
) {
    // `[env.vars]`: literals the manifest sets. **This key parsed, validated
    // and warned about `$` interpolation for the whole of the project's life
    // without ever being applied** — found while implementing `forward`
    // (`own-sandbox-environment`), the same shape of defect as
    // `ssh.forward_agent`.
    //
    // A manifest is committed, so these are configuration and never secrets;
    // anything whose value lives on the host goes through `forward` below.
    // Applied *after* the provider so a project can override what activation
    // set, which is the only ordering that makes the key useful.
    env.extend(manifest.env.vars.clone());

    // `[env] forward`: names here, values from devcroft's own environment.
    //
    // The declared exception to this change's rule that the invoking shell
    // does not reach the sandbox — and the simple credential path: a key
    // arrives because the project asked for it in a reviewable file, not
    // because someone's shell happened to hold it.
    //
    // **A missing variable warns rather than fails**, deliberately unlike a
    // brokered route's missing credential, which fails `up`. The difference is
    // what the sandbox depends on: a brokered route *is* the mechanism the
    // workload uses, so starting without it guarantees a confusing failure
    // later, whereas a forwarded variable is a convenience whose absence is
    // often correct on a different machine. Failing here would make an
    // unrelated project unbuildable for want of a variable it never needed.
    for name in &manifest.env.forward {
        match std::env::var(name) {
            Ok(value) => {
                env.insert(name.clone(), value);
            }
            Err(_) => eprintln!(
                "devcroft: warning: `{name}` is listed in [env] forward but is not set in this \
                 shell (fallback: the sandbox runs without it)"
            ),
        }
    }
}

/// Let the child `cmd` starts inherit `fds`, at the numbers they have here,
/// without ever clearing `FD_CLOEXEC` in this process.
///
/// **Why not clear `FD_CLOEXEC` here, then spawn.** In a process with other
/// threads, clearing it opens a window in which any child another thread
/// forks and execs inherits the fd *for good*, since nothing closes it at
/// exec any more. Measured in the fleet supervisor: a stopped agent's host
/// port stayed bound after its forwarder died, held by an unrelated process
/// that had inherited the listener. Here the flag is cleared in the forked
/// child only, where no other process can see it.
///
/// **Why the numbers do not move.** The first version `dup2`-ed each fd to
/// a fixed number (3, 4) in the child. In a busy process that number can be
/// another fd the child still needs: a later `pre_exec` closure's (measured:
/// a forwarder's `cgroup.procs` fd was 3, so its self-attach wrote into a
/// listening socket and died of SIGPIPE, exit 13), or the pipe `std` reports
/// exec errors on, which made `spawn` return success for a child that then
/// died. An fd this process holds already has a number nothing else uses.
pub(crate) fn pass_fds(cmd: &mut Command, fds: &[RawFd]) {
    let fds = fds.to_vec();
    // SAFETY: fcntl only, async-signal-safe, on fds this process owns, in
    // the forked child.
    unsafe {
        cmd.pre_exec(move || {
            for fd in &fds {
                if libc::fcntl(*fd, libc::F_SETFD, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn brew_hosts_need_a_prefix_a_deny_default_and_no_opt_out() {
        let mut m: crate::config::Manifest =
            crate::config::parse("[sandbox]\nname = \"p\"\n").unwrap().0;
        assert_eq!(super::brew_hosts_for(&m, Some("/opt/zb/abcd")).len(), 3);
        assert!(super::brew_hosts_for(&m, None).is_empty());
        m.network.brew = false;
        assert!(super::brew_hosts_for(&m, Some("/opt/zb/abcd")).is_empty());
        m.network.brew = true;
        m.network.default = crate::config::NetworkDefault::Allow;
        assert!(super::brew_hosts_for(&m, Some("/opt/zb/abcd")).is_empty());
    }

    #[test]
    fn brew_prefix_path_sits_between_project_and_shell() {
        use std::path::{Path, PathBuf};
        let dir = std::env::temp_dir().join(format!("dc-up-path-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let project_bin = dir.join("proj/bin");
        std::fs::create_dir_all(&project_bin).unwrap();
        let personal = vec![
            PathBuf::from("/opt/zb/abcd/bin"),
            PathBuf::from("/opt/zb/abcd/sbin"),
        ];
        let path = super::sandbox_path(
            Some(project_bin.to_str().unwrap()),
            &personal,
            Some(Path::new("/shell")),
            Some(Path::new("/runtime")),
            std::slice::from_ref(&dir),
        );
        assert_eq!(
            path,
            format!(
                "{}:/opt/zb/abcd/bin:/opt/zb/abcd/sbin:/shell:/runtime",
                project_bin.display()
            )
        );
        // Without a prefix, nothing between the project and the shell.
        let path = super::sandbox_path(
            Some(project_bin.to_str().unwrap()),
            &[],
            Some(Path::new("/shell")),
            Some(Path::new("/runtime")),
            std::slice::from_ref(&dir),
        );
        assert_eq!(path, format!("{}:/shell:/runtime", project_bin.display()));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn project_brew_is_found_only_when_executable() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("dc-up-pbrew-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let entries = format!("/nonexistent:{}", dir.display());
        assert_eq!(super::project_brew(Some(&entries)), None);
        let brew = dir.join("brew");
        std::fs::write(&brew, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&brew, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(super::project_brew(Some(&entries)), None);
        std::fs::set_permissions(&brew, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(super::project_brew(Some(&entries)), Some(brew));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn brew_prefix_survives_up_and_is_emptied_by_recreate() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("dc-up-brew-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        let project = std::path::Path::new("/proj");

        let prefix = super::brew_prefix_at(&root, project, "s", false)
            .unwrap()
            .map(std::path::PathBuf::from)
            .unwrap();
        std::fs::write(prefix.join("marker"), b"").unwrap();

        // `down` then `up`: same prefix, marker kept.
        let again = super::brew_prefix_at(&root, project, "s", false).unwrap();
        assert_eq!(again.as_deref(), prefix.to_str());
        assert!(prefix.join("marker").exists());

        // `up --recreate`: same prefix, emptied, still owned.
        super::brew_prefix_at(&root, project, "s", true).unwrap();
        assert!(!prefix.join("marker").exists());
        assert!(crate::brew_prefix::owned_by(&prefix, project, "s"));

        // Another sandbox's prefix is untouched by this one's recreate.
        let other = super::brew_prefix_at(&root, project, "t", false)
            .unwrap()
            .map(std::path::PathBuf::from)
            .unwrap();
        std::fs::write(other.join("marker"), b"").unwrap();
        super::brew_prefix_at(&root, project, "s", true).unwrap();
        assert!(other.join("marker").exists());

        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Only what the script added, and only what the policy refuses: a
    /// provider's `PATH` that already ends in the host's `/usr/bin` (flox's,
    /// nix's) is not the script's news, and the project is granted.
    #[test]
    fn only_an_added_ungranted_path_entry_is_named() {
        let compiled =
            policy::compile(&crate::config::parse("[sandbox]\nname = \"t\"\n").unwrap().0)
                .with_provider_grants("nix", &["/nix/store".to_owned()]);
        let before = "/nix/store/x-env/bin:/usr/bin:/bin";
        let overlay = crate::keeper::EnvOverlay {
            set: [(
                "PATH".to_owned(),
                format!("/opt/nowhere/bin:/work/p/node_modules/.bin:{before}"),
            )]
            .into(),
            unset: Vec::new(),
        };
        let root = Path::new("/work/p");
        assert_eq!(
            unreachable_exported_path(&overlay, Some(before), &compiled, root, None),
            ["/opt/nowhere/bin"]
        );
        assert_eq!(
            unreachable_exported_path(&overlay, None, &compiled, root, None),
            ["/opt/nowhere/bin", "/usr/bin", "/bin"],
            "without what it started from, the host's own entries would be named"
        );
    }

    use super::*;

    /// Everything the keeper's environment adds to the provider's is either
    /// for sessions (`SHELL`, `PATH`) or named internal, so sessions are
    /// handed none of it; and a project's own `DEVCROFT_*` is not.
    #[test]
    fn every_variable_the_keeper_adds_is_session_facing_or_internal() {
        let plan = policy::compile(&crate::config::parse("[sandbox]\nname = \"t\"\n").unwrap().0)
            .to_capability_plan();
        let env = std::collections::BTreeMap::new();
        let hooks = [("post_start", "true".to_owned())];
        let vars = KeeperEnv {
            env: &env,
            unset: &[],
            plan: &plan,
            shell: Path::new("/nix/store/x-bash/bin/sh"),
            services: Some("t"),
            hooks: &hooks,
            project_root: Path::new("/p"),
            sandbox_home: Path::new("/p/h"),
            relay: Some((1, Path::new("/s"))),
        }
        .vars();
        for (key, _) in vars {
            let key = key.to_string_lossy();
            assert!(
                key == "SHELL" || key == "PATH" || is_keeper_internal(&key),
                "{key} reaches sessions"
            );
        }
        assert!(!is_keeper_internal("DEVCROFT_NIX_E2E"));
        assert!(!is_keeper_internal("DEVCROFT_TASK"));
    }

    /// The shell's directory ends `PATH`, once, and the environment's own
    /// `SHELL` and entries come first.
    #[test]
    fn the_keeper_env_ends_path_in_the_shell_and_names_it() {
        let shell = Path::new("/nix/store/abc-bash/bin/sh");
        let plan = policy::compile(&crate::config::parse("[sandbox]\nname = \"t\"\n").unwrap().0)
            .to_capability_plan();
        let vars = |env: &std::collections::BTreeMap<String, String>, unset: &[String]| {
            let vars = KeeperEnv {
                env,
                unset,
                plan: &plan,
                shell,
                services: None,
                hooks: &[],
                project_root: Path::new("/p"),
                sandbox_home: Path::new("/p/h"),
                relay: None,
            }
            .vars();
            let last = |k: &str| {
                vars.iter()
                    .rev()
                    .find(|(key, _)| key == k)
                    .map(|(_, v)| v.to_string_lossy().into_owned())
            };
            (last("PATH"), last("SHELL"))
        };
        let env = |pairs: &[(&str, &str)]| {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect::<std::collections::BTreeMap<_, _>>()
        };

        let (path, sh) = vars(&env(&[("PATH", "/nix/store/x-node/bin:/usr/bin")]), &[]);
        assert_eq!(
            path.as_deref(),
            Some("/nix/store/x-node/bin:/usr/bin:/nix/store/abc-bash/bin")
        );
        assert_eq!(sh.as_deref(), Some("/nix/store/abc-bash/bin/sh"));

        let (path, sh) = vars(
            &env(&[
                ("PATH", "/nix/store/abc-bash/bin:/usr/bin"),
                ("SHELL", "/nix/store/y-zsh/bin/zsh"),
            ]),
            &[],
        );
        assert_eq!(path.as_deref(), Some("/nix/store/abc-bash/bin:/usr/bin"));
        assert_eq!(sh.as_deref(), Some("/nix/store/y-zsh/bin/zsh"));

        let (path, _) = vars(&env(&[("PATH", "/usr/bin")]), &["PATH".to_owned()]);
        assert_eq!(path.as_deref(), Some("/nix/store/abc-bash/bin"));
    }

    /// A flox environment declaring services, with no flox installed —
    /// the declarations are read from the manifest file, so this needs no
    /// tooling and can never self-skip. That matters here: every other
    /// test of this behaviour needs flox *and* nix *and* a reachable
    /// store, so on most hosts the refusal went unasserted.
    fn project_with_flox_services(tag: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("devcroft-up-services-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".flox/env")).unwrap();
        std::fs::write(
            root.join(".flox/env/manifest.toml"),
            "[services]\nweb.command = \"true\"\n",
        )
        .unwrap();
        root
    }

    fn loopback_manifest(extra: &str) -> Manifest {
        crate::config::parse(&format!(
            "[sandbox]\nname = \"lb\"\n[network]\ndefault = \"deny\"\n{extra}"
        ))
        .unwrap()
        .0
    }

    /// `allow-loopback-ephemeral-ports` spec: "A host that cannot give the
    /// sandbox its own namespace". The probe is not even consulted for a
    /// manifest that does not ask, so the default path pays nothing.
    #[cfg(target_os = "linux")]
    #[test]
    fn loopback_any_is_refused_at_backend_without_a_network_namespace() {
        let err = refuse_loopback_any_without_own_namespace(
            &loopback_manifest("loopback = \"any\"\n"),
            || false,
        )
        .expect_err("no namespace must refuse, not degrade");
        let UpError::Backend(msg) = err else {
            panic!("expected layer backend, got {err:?}");
        };
        assert!(
            msg.contains("network.loopback") && msg.contains("host's loopback"),
            "{msg}"
        );

        assert!(
            refuse_loopback_any_without_own_namespace(
                &loopback_manifest("loopback = \"any\"\n"),
                || true
            )
            .is_ok()
        );
        assert!(
            refuse_loopback_any_without_own_namespace(&loopback_manifest(""), || {
                panic!("a manifest without the key must not probe")
            })
            .is_ok()
        );
    }

    /// Spec: "macOS". Written, not yet run: this devcontainer is Linux.
    #[cfg(target_os = "macos")]
    #[test]
    fn loopback_any_is_refused_at_backend_on_macos() {
        let err = refuse_loopback_any_without_own_namespace(
            &loopback_manifest("loopback = \"any\"\n"),
            || true,
        )
        .expect_err("macOS has no per-sandbox loopback");
        let UpError::Backend(msg) = err else {
            panic!("expected layer backend, got {err:?}");
        };
        assert!(
            msg.contains("network.loopback") && msg.contains("Linux only"),
            "{msg}"
        );
    }

    /// `add-devbox-provider` task 3.6 / `add-devenv-services` task 3.3:
    /// a project whose services cannot run under the provider it names
    /// fails distinguishably, rather than coming up reporting none —
    /// which is indistinguishable from a project declaring none, the
    /// silent failure the `services` spec is written against.
    #[test]
    fn services_under_a_provider_that_cannot_run_them_fail_naming_that_provider() {
        for provider in ["nix", "devbox"] {
            let root = project_with_flox_services(provider);
            let err = ensure_no_services_declared_for_another_provider(
                &root,
                provider,
                &UpOptions::default(),
            )
            .expect_err("declared services under a provider without them must refuse");

            let UpError::Provider(crate::provider::ProviderError::ResolutionFailed(msg)) = err
            else {
                panic!("expected a provider-layer refusal, got {err:?}");
            };
            // The regression this pins: the message named `nix`
            // unconditionally, so a devbox user was told their provider
            // was one they had not written.
            assert!(
                msg.contains(&format!("`{provider}`")),
                "the refusal must name the provider the manifest declares, got: {msg}"
            );
            assert!(msg.contains("web"), "it must name the services, got: {msg}");
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    /// `--skip-hooks` promises nothing project-supplied runs, so refusing
    /// to start over services that would not have started anyway would
    /// make the escape hatch useless for debugging.
    #[test]
    fn skip_hooks_suppresses_the_refusal() {
        let root = project_with_flox_services("skiphooks");
        let opts = UpOptions {
            skip_hooks: true,
            ..UpOptions::default()
        };
        assert!(ensure_no_services_declared_for_another_provider(&root, "devbox", &opts).is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The control: a project with no flox environment declares nothing,
    /// so the refusal must not fire. Without this, a version that refused
    /// unconditionally would pass the test above.
    #[test]
    fn a_project_declaring_no_services_is_not_refused() {
        let root =
            std::env::temp_dir().join(format!("devcroft-up-services-none-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        assert!(
            ensure_no_services_declared_for_another_provider(
                &root,
                "devbox",
                &UpOptions::default()
            )
            .is_ok()
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
