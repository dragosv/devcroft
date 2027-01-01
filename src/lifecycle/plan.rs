//! Static, read-only startup planner (`devcroft up --plan`,
//! `add-ux-diagnostics` D4).
//!
//! Deliberately separate from [`super::up`]: never invokes a provider binary,
//! never executes hooks or credential commands, never acquires lifecycle locks
//! or artifact leases, never sweeps stores, never mutates trust approval
//! records, never creates state directories, and never binds sockets or
//! reserves ports.

use std::fmt::Write as _;
use std::io;
use std::path::Path;

use crate::config::{Manifest, NetworkDefault, NetworkLoopback};
use crate::policy::{self, DegradedCapability};
use crate::provider::{ProviderEntry, ProviderKind, UntrustedProviderPolicy};
use crate::trust::{self, NotApplied, TrustState};

use super::state::{self, AgentMetaState, Allocation, Health, Meta, StatePaths};
use super::up::{UpOptions, ssh_tunnel_hint};

/// The discrete action `devcroft up` would take given current static inputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanAction {
    /// No prior sandbox state exists; `up` would resolve and create it.
    Create,
    /// Prior `Meta` exists with no running keeper; `up` would start it.
    StartExisting,
    /// A healthy keeper is running and reusable without `--recreate`.
    ReuseHealthy,
    /// A stale pidfile/socket was left behind; `up` would recover and start.
    RecoverStale,
    /// `--recreate` requested; `up` would tear down (if running) and rebuild.
    Recreate,
    /// Static admission, configuration, or backend checks refuse startup.
    Refuse,
}

impl PlanAction {
    pub fn as_str(self) -> &'static str {
        match self {
            PlanAction::Create => "create",
            PlanAction::StartExisting => "start_existing",
            PlanAction::ReuseHealthy => "reuse_healthy",
            PlanAction::RecoverStale => "recover_stale",
            PlanAction::Recreate => "recreate",
            PlanAction::Refuse => "refuse",
        }
    }
}

/// One static blocking refusal discovered by [`plan_up`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanRefusal {
    pub layer: &'static str,
    pub exit_code: i32,
    pub reason: String,
}

/// Static status of a user `[credentials] env` variable (never carries values).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedCredential {
    pub name: String,
    pub status: &'static str,
}

/// Static status of a `[[credentials.broker]]` entry (never carries secrets).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedBroker {
    pub env: String,
    pub host: String,
    pub status: &'static str,
}

/// Candidate agent selection summary in a static plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedAgent {
    pub state: &'static str,
    pub recipe: Option<String>,
    pub version: Option<String>,
    pub auth_mode: Option<String>,
    pub broker_status: Option<&'static str>,
}

/// Facts derived statically from the current manifest, CLI flags, and user
/// configuration after read-only trust admission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclaredPlan {
    pub sandbox_name: String,
    pub project_root: String,
    pub provider: String,
    pub guarantee_tier: Option<String>,
    pub trust_state: Option<TrustState>,
    pub manifest_sha256: Option<String>,
    pub would_invalidate_approval: bool,
    pub not_applied: Vec<NotApplied>,
    pub network_default: &'static str,
    pub network_allow: Vec<String>,
    pub network_ports: Vec<u16>,
    pub network_loopback: &'static str,
    pub declared_service_ports: Vec<String>,
    pub has_post_create_hook: bool,
    pub has_post_start_hook: bool,
    pub skip_hooks: bool,
    pub credentials: Vec<PlannedCredential>,
    pub brokers: Vec<PlannedBroker>,
    pub agent: Option<PlannedAgent>,
    pub tools: Option<String>,
    pub degraded_capabilities: Vec<DegradedCapability>,
}

/// Facts read from an existing sandbox generation (`meta.json` + live health),
/// never exposing `proxy_token` or secret values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedPlan {
    pub keeper: &'static str,
    pub project_root: String,
    pub provider: Option<String>,
    pub resolved_backend: String,
    pub trust_state: Option<TrustState>,
    pub manifest_sha256: Option<String>,
    pub manifest_matches_disk: Option<bool>,
    pub declared_services: Vec<String>,
    pub allocations: Vec<Allocation>,
    pub credentials: Vec<String>,
    pub brokers: Vec<(String, String)>,
    pub agent: String,
    pub runtime_generation: Option<u32>,
}

/// Complete static, read-only startup plan returned by [`plan_up`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpPlan {
    pub action: PlanAction,
    pub refusals: Vec<PlanRefusal>,
    pub notes: Vec<String>,
    pub declared: DeclaredPlan,
    pub recorded: Option<RecordedPlan>,
    pub unknown_until_resolution: Vec<String>,
}

impl UpPlan {
    /// Exit code following the CLI error contract (`0` when actionable, else
    /// the highest-priority refusal's layer code).
    pub fn exit_code(&self) -> i32 {
        self.refusals.first().map_or(0, |r| r.exit_code)
    }

    /// Renders the plan as deterministic human-readable text with explicit
    /// `declared`, `recorded`, and `unknown_until_resolution` sections.
    pub fn render_text(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "action: {}", self.action.as_str());
        for refusal in &self.refusals {
            let _ = writeln!(out, "refuse: {}: {}", refusal.layer, refusal.reason);
        }
        for note in &self.notes {
            let _ = writeln!(out, "note: {note}");
        }

        let _ = writeln!(out, "\ndeclared:");
        let _ = writeln!(out, "  sandbox: {}", self.declared.sandbox_name);
        let _ = writeln!(out, "  project_root: {}", self.declared.project_root);
        let _ = writeln!(out, "  provider: {}", self.declared.provider);
        if let Some(tier) = &self.declared.guarantee_tier {
            let _ = writeln!(out, "  guarantee: {tier}");
        }
        match self.declared.trust_state {
            Some(TrustState::Trusted) => {
                let _ = writeln!(out, "  trust: trusted");
            }
            Some(TrustState::Untrusted) => {
                let extra = if self.declared.would_invalidate_approval {
                    " (previous approval would be invalidated on up)"
                } else {
                    ""
                };
                let _ = writeln!(out, "  trust: untrusted{extra}");
            }
            None => {
                let _ = writeln!(out, "  trust: unknown");
            }
        }
        if let Some(sha) = &self.declared.manifest_sha256 {
            let _ = writeln!(out, "  manifest.sha256: {sha}");
        }
        for na in &self.declared.not_applied {
            let _ = writeln!(out, "  not_applied: {} ({})", na.key, na.summary);
        }
        let _ = writeln!(
            out,
            "  network: default={}, loopback={}, allow=[{}], ports=[{}]",
            self.declared.network_default,
            self.declared.network_loopback,
            self.declared.network_allow.join(", "),
            self.declared
                .network_ports
                .iter()
                .map(u16::to_string)
                .collect::<Vec<_>>()
                .join(", "),
        );
        if !self.declared.declared_service_ports.is_empty() {
            let _ = writeln!(
                out,
                "  network.services: {}",
                self.declared.declared_service_ports.join(", ")
            );
        }
        let _ = writeln!(
            out,
            "  hooks: post_create={}, post_start={}, skip_hooks={}",
            self.declared.has_post_create_hook,
            self.declared.has_post_start_hook,
            self.declared.skip_hooks
        );
        if let Some(tools) = &self.declared.tools {
            let _ = writeln!(out, "  tools: {tools}");
        }
        for c in &self.declared.credentials {
            let _ = writeln!(out, "  credential: {} ({})", c.name, c.status);
        }
        for b in &self.declared.brokers {
            let _ = writeln!(out, "  broker: {} -> {} ({})", b.env, b.host, b.status);
        }
        if let Some(agent) = &self.declared.agent {
            match (&agent.recipe, &agent.version, &agent.auth_mode) {
                (Some(r), Some(v), Some(a)) => {
                    let _ = writeln!(out, "  agent: {r} {v} (state={}, auth={a})", agent.state);
                }
                _ => {
                    let _ = writeln!(out, "  agent: {}", agent.state);
                }
            }
            if let Some(bs) = agent.broker_status {
                let _ = writeln!(out, "  agent.broker: {bs}");
            }
        }
        if self.declared.degraded_capabilities.is_empty() {
            let _ = writeln!(out, "  degraded: none");
        } else {
            for d in &self.declared.degraded_capabilities {
                let _ = writeln!(out, "  degraded: {d}");
            }
        }

        let _ = writeln!(out, "\nrecorded:");
        match &self.recorded {
            None => {
                let _ = writeln!(out, "  state: none");
            }
            Some(rec) => {
                let _ = writeln!(out, "  keeper: {}", rec.keeper);
                let _ = writeln!(out, "  project_root: {}", rec.project_root);
                let _ = writeln!(
                    out,
                    "  provider: {}",
                    rec.provider.as_deref().unwrap_or("unrecorded (legacy)")
                );
                let _ = writeln!(out, "  backend: {}", rec.resolved_backend);
                match rec.trust_state {
                    Some(TrustState::Trusted) => {
                        let _ = writeln!(out, "  trust: trusted");
                    }
                    Some(TrustState::Untrusted) => {
                        let _ = writeln!(out, "  trust: untrusted");
                    }
                    None => {
                        let _ = writeln!(out, "  trust: unrecorded (legacy)");
                    }
                }
                if let Some(sha) = &rec.manifest_sha256 {
                    let status = match rec.manifest_matches_disk {
                        Some(true) => " (matches disk)",
                        Some(false) => " (changed on disk)",
                        None => "",
                    };
                    let _ = writeln!(out, "  manifest.sha256: {sha}{status}");
                }
                if let Some(gen_num) = rec.runtime_generation {
                    let _ = writeln!(out, "  runtime.generation: {gen_num}");
                }
                if !rec.declared_services.is_empty() {
                    let _ = writeln!(out, "  services: {}", rec.declared_services.join(", "));
                }
                for a in &rec.allocations {
                    let _ = writeln!(out, "  port: {}={} (service {})", a.var, a.port, a.service);
                }
                if !rec.credentials.is_empty() {
                    let _ = writeln!(out, "  credentials: {}", rec.credentials.join(", "));
                }
                for (env, host) in &rec.brokers {
                    let _ = writeln!(out, "  broker: {env} -> {host}");
                }
                let _ = writeln!(out, "  agent: {}", rec.agent);
            }
        }

        let _ = writeln!(out, "\nunknown_until_resolution:");
        for item in &self.unknown_until_resolution {
            let _ = writeln!(out, "  - {item}");
        }
        out
    }
}

/// Computes a static, read-only startup plan for `manifest` at `project_root`.
///
/// Performs zero filesystem mutations, zero provider calls, zero hook runs,
/// zero credential command executions, and zero socket/port reservations.
pub fn plan_up(
    manifest: &Manifest,
    project_root: &Path,
    opts: &UpOptions<'_>,
    non_interactive_recreate_needs_yes: bool,
) -> Result<UpPlan, io::Error> {
    let mut refusals: Vec<PlanRefusal> = Vec::new();
    let mut notes: Vec<String> = Vec::new();

    if non_interactive_recreate_needs_yes {
        notes.push(
            "running `devcroft up --recreate` non-interactively will require `--yes`".to_string(),
        );
    }

    if let Err(e) = policy::check_project_root_against_baseline_denials(project_root) {
        refusals.push(PlanRefusal {
            layer: "config",
            exit_code: 2,
            reason: e.to_string(),
        });
    }
    if let Err(msg) = crate::locale::check_manifest(manifest) {
        refusals.push(PlanRefusal {
            layer: "config",
            exit_code: 2,
            reason: msg,
        });
    }

    let provider_kind = match ProviderKind::from_name(&manifest.env.provider) {
        Ok(k) => Some(k),
        Err(e) => {
            refusals.push(PlanRefusal {
                layer: "provider",
                exit_code: 3,
                reason: e.to_string(),
            });
            None
        }
    };

    let paths = StatePaths::new(&manifest.sandbox.name)?;
    let previous_meta = state::read_meta(&paths.meta)?;
    let health = state::health(&paths).unwrap_or(Health::None);

    if let Some(meta) = &previous_meta
        && meta.project_root != project_root.to_string_lossy()
    {
        refusals.push(PlanRefusal {
            layer: "config",
            exit_code: 2,
            reason: format!(
                "sandbox '{}' already exists for a different project root (recorded: {}, current: {}); \
                 pass `--name <other>`",
                manifest.sandbox.name,
                meta.project_root,
                project_root.display()
            ),
        });
    }

    let is_healthy_reuse = !opts.recreate && matches!(health, Health::Healthy(_));
    if is_healthy_reuse
        && let Some(meta) = &previous_meta
        && let Err(msg) = trust::check_attach(&manifest.sandbox.name, project_root, meta)
    {
        refusals.push(PlanRefusal {
            layer: "config",
            exit_code: 2,
            reason: msg,
        });
    }

    let effective_has_netns = trust::default_has_own_netns();
    let loaded_on_disk = crate::config::load_verified_at(project_root);
    let mut effective_manifest_opt: Option<trust::EffectiveManifest> = None;
    match &loaded_on_disk {
        Ok(loaded) => match trust::admit_read_only(loaded, effective_has_netns) {
            Ok(mut eff) => {
                eff.manifest.sandbox.name = manifest.sandbox.name.clone();
                effective_manifest_opt = Some(eff);
            }
            Err(e) => refusals.push(PlanRefusal {
                layer: "config",
                exit_code: 2,
                reason: format!("trust admission: {e}"),
            }),
        },
        Err(crate::config::ConfigError::UnsafeManifest { path, reason }) => {
            refusals.push(PlanRefusal {
                layer: "config",
                exit_code: 2,
                reason: format!("unsafe manifest {}: {reason}", path.display()),
            });
        }
        Err(e) => {
            if !(is_healthy_reuse
                && previous_meta
                    .as_ref()
                    .is_some_and(|m| m.trust_state == Some(TrustState::Untrusted)))
            {
                refusals.push(PlanRefusal {
                    layer: "config",
                    exit_code: 2,
                    reason: format!("reading manifest for admission: {e}"),
                });
            }
        }
    }

    let effective_ref: &Manifest = effective_manifest_opt
        .as_ref()
        .map_or(manifest, |e| &e.manifest);
    let trust_state = effective_manifest_opt.as_ref().map(|e| e.trust_state);
    let manifest_sha256 = effective_manifest_opt
        .as_ref()
        .map(|e| e.manifest_sha256.clone());
    let would_invalidate_approval = effective_manifest_opt
        .as_ref()
        .is_some_and(|e| e.just_invalidated);
    let not_applied = effective_manifest_opt
        .as_ref()
        .map(|e| e.not_applied.clone())
        .unwrap_or_default();

    let is_untrusted = trust_state == Some(TrustState::Untrusted);
    if !is_healthy_reuse
        && is_untrusted
        && let Some(kind) = &provider_kind
    {
        match kind.untrusted_checkout_policy() {
            UntrustedProviderPolicy::RefuseEvaluator => refusals.push(PlanRefusal {
                layer: "config",
                exit_code: 2,
                reason: format!(
                    "untrusted checkout: provider `{}` evaluates repository definitions on the host; \
                     run `devcroft trust` to approve this manifest, or `devcroft up --file-only`",
                    kind.static_name()
                ),
            }),
            UntrustedProviderPolicy::RefuseDynamicUrls => refusals.push(PlanRefusal {
                layer: "config",
                exit_code: 2,
                reason: format!(
                    "untrusted checkout: provider `{}` downloads from repository-chosen URLs; \
                     run `devcroft trust` to approve this manifest, or `devcroft up --file-only`",
                    kind.static_name()
                ),
            }),
            UntrustedProviderPolicy::RefuseUnqualified => refusals.push(PlanRefusal {
                layer: "config",
                exit_code: 2,
                reason: format!(
                    "untrusted checkout: provider `{}` is not yet qualified for untrusted checkouts; \
                     run `devcroft trust` to approve this manifest",
                    kind.static_name()
                ),
            }),
            UntrustedProviderPolicy::Allowed => {}
        }
    }

    if !is_healthy_reuse {
        if let Some(pinned) = effective_ref.runtime.generation
            && pinned != crate::runtime::GENERATION
        {
            refusals.push(PlanRefusal {
                layer: "config",
                exit_code: 2,
                reason: format!(
                    "this project pins runtime generation {pinned}, but this devcroft embeds generation {}",
                    crate::runtime::GENERATION
                ),
            });
        }

        if let Some((svc_name, _)) = effective_ref
            .network
            .services
            .iter()
            .find(|(_, s)| s.expose)
        {
            refusals.push(PlanRefusal {
                layer: "config",
                exit_code: 2,
                reason: format!(
                    "network.services.{svc_name}.expose: host mapping is not yet implemented for `devcroft up`; \
                     reach the service with `{}` meanwhile",
                    ssh_tunnel_hint(&effective_ref.sandbox.name)
                ),
            });
        }
    }

    // Credentials and brokers: static inspection only, NEVER reading secret
    // values or executing credential commands.
    let compiled_effective = policy::compile(effective_ref);
    let mut planned_credentials = Vec::new();
    for name in opts.credentials {
        let status = if !is_healthy_reuse && is_untrusted {
            "withheld (untrusted checkout)"
        } else if is_healthy_reuse {
            "reused (not rechecked on healthy reuse)"
        } else if effective_ref.env.vars.contains_key(name) {
            refusals.push(PlanRefusal {
                layer: "config",
                exit_code: 2,
                reason: format!(
                    "`{name}` is requested by `[credentials] env` and also set by `[env.vars]`"
                ),
            });
            "conflict with [env.vars]"
        } else if std::env::var_os(name).is_none() {
            refusals.push(PlanRefusal {
                layer: "config",
                exit_code: 2,
                reason: format!(
                    "`{name}` is requested by `[credentials] env` but is not set in this shell"
                ),
            });
            "missing in shell env"
        } else {
            "present in shell env"
        };
        planned_credentials.push(PlannedCredential {
            name: name.clone(),
            status,
        });
    }

    let mut planned_brokers = Vec::new();
    for b in opts.brokers {
        let status = if !is_healthy_reuse && is_untrusted {
            "withheld (untrusted checkout)"
        } else if is_healthy_reuse {
            "reused (not rechecked on healthy reuse)"
        } else if !compiled_effective.network_block {
            refusals.push(PlanRefusal {
                layer: "config",
                exit_code: 2,
                reason: format!(
                    "credentials.broker (`{}`): requires `network.default = \"deny\"` with `{}` in `network.allow`",
                    b.env, b.host
                ),
            });
            "refused (network.default is allow)"
        } else if !policy::why_host(&compiled_effective, &b.host).allowed {
            refusals.push(PlanRefusal {
                layer: "config",
                exit_code: 2,
                reason: format!(
                    "credentials.broker (`{}`): `{}` is not in `network.allow`",
                    b.env, b.host
                ),
            });
            "refused (host not allowed)"
        } else if effective_ref.env.vars.contains_key(&b.env)
            || effective_ref.env.vars.contains_key(&b.endpoint_env)
        {
            refusals.push(PlanRefusal {
                layer: "config",
                exit_code: 2,
                reason: format!(
                    "credentials.broker (`{}`): variable also set by `[env.vars]`",
                    b.env
                ),
            });
            "conflict with [env.vars]"
        } else if std::env::var_os(&b.env).is_none() {
            refusals.push(PlanRefusal {
                layer: "config",
                exit_code: 2,
                reason: format!(
                    "credentials.broker (`{}`): `{}` is not set in this shell",
                    b.env, b.env
                ),
            });
            "missing in shell env"
        } else {
            "declared (env present; proxy route not started in plan)"
        };
        planned_brokers.push(PlannedBroker {
            env: b.env.clone(),
            host: b.host.clone(),
            status,
        });
    }

    // Candidate agent selection: purely static catalog resolution without
    // artifact downloads, materialization, or credential command execution.
    let mut has_unverified_agent_work = false;
    let planned_agent = if let Some(agent_opts) = opts.agent {
        match crate::agent_package::HostPlatform::current() {
            Ok(host_platform) => {
                match crate::agent_package::resolve_selection(
                    &crate::agent_package::SelectionContext {
                        existing_meta: previous_meta.as_ref(),
                        recreate: opts.recreate,
                        flags: agent_opts.flags,
                        user_agent: agent_opts.user_config.agent.as_ref(),
                        catalog: agent_opts.catalog,
                        platform: &host_platform.platform_id,
                        cwd: agent_opts.cwd,
                        project_root,
                        sandbox_name: &effective_ref.sandbox.name,
                        manifest_sandbox_name: agent_opts.manifest_sandbox_name,
                    },
                ) {
                    Ok(sel) => match sel.next_state {
                        AgentMetaState::Unset => None,
                        AgentMetaState::Disabled => Some(PlannedAgent {
                            state: "disabled",
                            recipe: None,
                            version: None,
                            auth_mode: None,
                            broker_status: None,
                        }),
                        AgentMetaState::Selected(rec) => {
                            has_unverified_agent_work = true;
                            if !is_healthy_reuse {
                                if rec.source
                                    == crate::agent_package::recipe::RecipeSource::Embedded
                                        .display_label()
                                {
                                    match crate::agent_qualification::QualificationRecord::embedded(
                                    ) {
                                        Ok(record) => {
                                            if let Err(msg) = record.check_qualified(
                                                &rec.recipe,
                                                &rec.resolved_version,
                                                &rec.resolved_recipe.platform,
                                                crate::agent_qualification::LaunchPath::AgentRun,
                                                &rec.auth_mode,
                                            ) {
                                                refusals.push(PlanRefusal {
                                                    layer: "config",
                                                    exit_code: 2,
                                                    reason: msg,
                                                });
                                            }
                                        }
                                        Err(e) => refusals.push(PlanRefusal {
                                            layer: "config",
                                            exit_code: 2,
                                            reason: format!("reading qualification record: {e}"),
                                        }),
                                    }
                                }
                                if rec.resolved_recipe.requires.loopback_any
                                    && effective_ref.network.loopback != NetworkLoopback::Any
                                {
                                    refusals.push(PlanRefusal {
                                        layer: "config",
                                        exit_code: 2,
                                        reason: format!(
                                            "agent `{}` requires `network.loopback = \"any\"` in devcroft.toml",
                                            rec.recipe
                                        ),
                                    });
                                }
                            }
                            let broker_status = if rec.resolved_recipe.auth.broker.is_none() {
                                None
                            } else {
                                Some(
                                    "unverified (candidate agent broker; not verified in static plan)",
                                )
                            };
                            Some(PlannedAgent {
                                state: "candidate",
                                recipe: Some(rec.recipe),
                                version: Some(rec.resolved_version),
                                auth_mode: Some(rec.auth_mode),
                                broker_status,
                            })
                        }
                    },
                    Err(e) => {
                        refusals.push(PlanRefusal {
                            layer: match e {
                                crate::agent_package::AgentPackageError::Config(_) => "config",
                                crate::agent_package::AgentPackageError::Provider(_) => "provider",
                                crate::agent_package::AgentPackageError::Backend(_) => "backend",
                            },
                            exit_code: e.exit_code(),
                            reason: e.to_string(),
                        });
                        None
                    }
                }
            }
            Err(e) => {
                refusals.push(PlanRefusal {
                    layer: "config",
                    exit_code: e.exit_code(),
                    reason: e.to_string(),
                });
                None
            }
        }
    } else {
        None
    };

    let action = if !refusals.is_empty() {
        PlanAction::Refuse
    } else if opts.recreate {
        PlanAction::Recreate
    } else {
        match health {
            Health::Healthy(_) => PlanAction::ReuseHealthy,
            Health::Stale(_) => PlanAction::RecoverStale,
            Health::None if previous_meta.is_some() => PlanAction::StartExisting,
            Health::None => PlanAction::Create,
        }
    };

    let recorded = previous_meta
        .as_ref()
        .map(|meta| recorded_from_meta(meta, health, manifest_sha256.as_deref()));

    let mut unknown_until_resolution = Vec::new();
    if action == PlanAction::ReuseHealthy {
        unknown_until_resolution.push(
            "live service readiness and active session counts (observed by `devcroft status`)"
                .to_string(),
        );
    } else {
        unknown_until_resolution.push(
            "provider environment variables, closure/store grants, and cache/download work (resolved at up)"
                .to_string(),
        );
        unknown_until_resolution.push(
            "provider-declared services, dependencies, and readiness probes (resolved at up)"
                .to_string(),
        );
        unknown_until_resolution
            .push("port allocations for newly resolved services (resolved at up)".to_string());
        unknown_until_resolution.push(
            "provider activation hook presence and execution result (resolved at up)".to_string(),
        );
        if has_unverified_agent_work {
            unknown_until_resolution.push(
                "candidate agent artifact verification, broker routes, and credential commands (not executed in static plan)"
                    .to_string(),
            );
        }
    }

    let declared = DeclaredPlan {
        sandbox_name: effective_ref.sandbox.name.clone(),
        project_root: project_root.display().to_string(),
        provider: effective_ref.env.provider.clone(),
        guarantee_tier: provider_kind.map(|k| k.tier().describe().to_string()),
        trust_state,
        manifest_sha256,
        would_invalidate_approval,
        not_applied,
        network_default: match effective_ref.network.default {
            NetworkDefault::Deny => "deny",
            NetworkDefault::Allow => "allow",
        },
        network_allow: effective_ref.network.allow.clone(),
        network_ports: effective_ref.network.ports.clone(),
        network_loopback: match effective_ref.network.loopback {
            NetworkLoopback::Declared => "declared",
            NetworkLoopback::Any => "any",
        },
        declared_service_ports: effective_ref.network.services.keys().cloned().collect(),
        has_post_create_hook: effective_ref.hooks.post_create.is_some(),
        has_post_start_hook: effective_ref.hooks.post_start.is_some(),
        skip_hooks: opts.skip_hooks,
        credentials: planned_credentials,
        brokers: planned_brokers,
        agent: planned_agent,
        tools: opts
            .tools
            .map(|t| format!("{} ({})", t.path.display(), t.provider.static_name())),
        degraded_capabilities: policy::detect_degraded(&compiled_effective),
    };

    Ok(UpPlan {
        action,
        refusals,
        notes,
        declared,
        recorded,
        unknown_until_resolution,
    })
}

fn recorded_from_meta(
    meta: &Meta,
    health: Health,
    current_manifest_sha256: Option<&str>,
) -> RecordedPlan {
    let keeper = match health {
        Health::None => "not_running",
        Health::Stale(_) => "stale",
        Health::Healthy(_) => "healthy",
    };
    let manifest_matches_disk = meta
        .manifest_sha256
        .as_deref()
        .zip(current_manifest_sha256)
        .map(|(rec, cur)| rec == cur);
    let agent = match &meta.agent_state {
        AgentMetaState::Unset => "unset".to_string(),
        AgentMetaState::Disabled => "disabled".to_string(),
        AgentMetaState::Selected(rec) => {
            format!(
                "{} {} (auth={})",
                rec.recipe, rec.resolved_version, rec.auth_mode
            )
        }
    };
    RecordedPlan {
        keeper,
        project_root: meta.project_root.clone(),
        provider: meta.provider.clone(),
        resolved_backend: meta.resolved_backend.clone(),
        trust_state: meta.trust_state,
        manifest_sha256: meta.manifest_sha256.clone(),
        manifest_matches_disk,
        declared_services: meta.declared_services.clone(),
        allocations: meta.allocations.clone(),
        credentials: meta.credentials.clone(),
        brokers: meta
            .brokers
            .iter()
            .map(|b| (b.env.clone(), b.host.clone()))
            .collect(),
        agent,
        runtime_generation: meta.runtime_generation,
    }
}
