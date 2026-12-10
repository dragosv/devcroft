//! Agent recipe selection state machine, deterministic auth mode precedence,
//! `--agent-upgrade`, staleness detection, `mode1_recipes` provenance, and
//! copyable remedy formatting (`add-agent-packages` Task 2.4).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use super::AgentPackageError;
use super::catalog::Catalog;
use super::recipe::{AuthStateDecl, LoadedRecipe, ResolvedRecipe};
use crate::config::{AgentSelectionConfig, discover};
use crate::lifecycle::{AgentMetaState, Meta, RecordedAgent};

/// Current protocol version recorded on [`RecordedAgent`].
pub const AGENT_PROTOCOL_VERSION: u32 = 1;

/// CLI flags governing agent selection during `up` / `up --recreate`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentCliFlags {
    pub agent: Option<String>,
    pub agent_auth: Option<String>,
    pub no_agent: bool,
    pub agent_from_config: bool,
    pub agent_upgrade: bool,
    pub drop_auth_state: bool,
}

impl AgentCliFlags {
    /// Whether any selection/mode flag was supplied.
    pub fn has_selector(&self) -> bool {
        self.agent.is_some()
            || self.agent_auth.is_some()
            || self.no_agent
            || self.agent_from_config
            || self.agent_upgrade
    }

    /// Validates mutual exclusions and preconditions at layer `config`.
    pub fn validate(
        &self,
        recreate: bool,
        user_agent: Option<&AgentSelectionConfig>,
    ) -> Result<(), AgentPackageError> {
        let mut modes: Vec<&'static str> = Vec::new();
        if self.agent.is_some() {
            modes.push("--agent");
        }
        if self.no_agent {
            modes.push("--no-agent");
        }
        if self.agent_from_config {
            modes.push("--agent-from-config");
        }
        if self.agent_upgrade {
            modes.push("--agent-upgrade");
        }
        if modes.len() > 1 {
            return Err(AgentPackageError::Config(format!(
                "{} cannot be combined together",
                modes.join(", ")
            )));
        }
        if self.agent_upgrade && !recreate {
            return Err(AgentPackageError::Config(
                "`--agent-upgrade` requires `--recreate`".to_string(),
            ));
        }
        if self.drop_auth_state && !recreate {
            return Err(AgentPackageError::Config(
                "`--drop-auth-state` requires `--recreate`".to_string(),
            ));
        }
        if self.agent_auth.is_some() && self.no_agent {
            return Err(AgentPackageError::Config(
                "`--agent-auth` cannot be combined with `--no-agent`".to_string(),
            ));
        }
        if self.agent_from_config && user_agent.is_none() {
            return Err(AgentPackageError::Config(
                "`--agent-from-config` requires an `[agent]` table in the user configuration (pass `--no-agent` to opt out)".to_string(),
            ));
        }
        Ok(())
    }

    fn selector_flag_args(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(ref r) = self.agent {
            out.push("--agent".to_string());
            out.push(shell_quote(r));
        }
        if let Some(ref a) = self.agent_auth {
            out.push("--agent-auth".to_string());
            out.push(shell_quote(a));
        }
        if self.no_agent {
            out.push("--no-agent".to_string());
        }
        if self.agent_from_config {
            out.push("--agent-from-config".to_string());
        }
        if self.agent_upgrade {
            out.push("--agent-upgrade".to_string());
        }
        out
    }
}

/// Auth-mode change on the same recipe during `up --recreate`, checked before
/// teardown (`add-agent-packages` 2.4b).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthModeTransition {
    pub recipe: String,
    pub old_mode: String,
    pub new_mode: String,
    pub old_state: Option<AuthStateDecl>,
}

/// Changes between the recorded recipe snapshot and the upgraded resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpgradeDiff {
    pub recipe: String,
    pub old_version: String,
    pub new_version: String,
    pub old_object_id: String,
    pub new_object_id: String,
    pub old_recipe_digest: String,
    pub new_recipe_digest: String,
    pub old_auth_mode: String,
    pub new_auth_mode: String,
    pub added_hosts: Vec<String>,
    pub removed_hosts: Vec<String>,
    pub changed_launch_env: Vec<(String, Option<String>, Option<String>)>,
    pub changed_reserved_env: bool,
}

impl UpgradeDiff {
    fn between(old: &RecordedAgent, new_rec: &RecordedAgent) -> Self {
        let old_hosts: BTreeSet<&str> = old
            .resolved_recipe
            .hosts
            .iter()
            .map(String::as_str)
            .collect();
        let new_hosts: BTreeSet<&str> = new_rec
            .resolved_recipe
            .hosts
            .iter()
            .map(String::as_str)
            .collect();

        let added_hosts = new_hosts
            .difference(&old_hosts)
            .map(|s| (*s).to_string())
            .collect();
        let removed_hosts = old_hosts
            .difference(&new_hosts)
            .map(|s| (*s).to_string())
            .collect();

        let mut env_keys: BTreeSet<&str> = old
            .resolved_recipe
            .launch_env
            .keys()
            .map(String::as_str)
            .collect();
        env_keys.extend(
            new_rec
                .resolved_recipe
                .launch_env
                .keys()
                .map(String::as_str),
        );
        let mut changed_launch_env = Vec::new();
        for k in env_keys {
            let o = old.resolved_recipe.launch_env.get(k);
            let n = new_rec.resolved_recipe.launch_env.get(k);
            if o != n {
                changed_launch_env.push((k.to_string(), o.cloned(), n.cloned()));
            }
        }

        let mut old_res = old.resolved_recipe.reserved_env.clone();
        old_res.sort();
        let mut new_res = new_rec.resolved_recipe.reserved_env.clone();
        new_res.sort();

        Self {
            recipe: old.recipe.clone(),
            old_version: old.resolved_version.clone(),
            new_version: new_rec.resolved_version.clone(),
            old_object_id: old.object_id.clone(),
            new_object_id: new_rec.object_id.clone(),
            old_recipe_digest: old.recipe_digest.clone(),
            new_recipe_digest: new_rec.recipe_digest.clone(),
            old_auth_mode: old.auth_mode.clone(),
            new_auth_mode: new_rec.auth_mode.clone(),
            added_hosts,
            removed_hosts,
            changed_launch_env,
            changed_reserved_env: old_res != new_res,
        }
    }

    /// Formats a human-readable summary printed before applying `--agent-upgrade`.
    pub fn format_summary(&self) -> String {
        let mut lines = vec![format!(
            "agent upgrade `{}`: {} -> {}",
            self.recipe, self.old_version, self.new_version
        )];
        if self.old_object_id != self.new_object_id {
            lines.push(format!(
                "  artifacts: object {} -> {}",
                &self.old_object_id[..12.min(self.old_object_id.len())],
                &self.new_object_id[..12.min(self.new_object_id.len())]
            ));
        } else {
            lines.push(format!(
                "  artifacts: unchanged (object {})",
                &self.new_object_id[..12.min(self.new_object_id.len())]
            ));
        }
        if self.old_auth_mode != self.new_auth_mode {
            lines.push(format!(
                "  auth: {} -> {}",
                self.old_auth_mode, self.new_auth_mode
            ));
        } else {
            lines.push(format!("  auth: {} (unchanged)", self.new_auth_mode));
        }
        if !self.added_hosts.is_empty() || !self.removed_hosts.is_empty() {
            lines.push(format!(
                "  hosts: +[{}] -[{}]",
                self.added_hosts.join(", "),
                self.removed_hosts.join(", ")
            ));
        } else {
            lines.push("  hosts: unchanged".to_string());
        }
        if !self.changed_launch_env.is_empty() || self.changed_reserved_env {
            lines.push("  env: recipe launch/reserved_env updated".to_string());
        }
        lines.join("\n")
    }
}

/// Output of [`resolve_selection`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectionOutcome {
    pub next_state: AgentMetaState,
    pub upgrade_diff: Option<UpgradeDiff>,
    pub auth_transition: Option<AuthModeTransition>,
}

/// Context needed to resolve agent selection for a sandbox `up` / `up --recreate`.
pub struct SelectionContext<'a> {
    pub existing_meta: Option<&'a Meta>,
    pub recreate: bool,
    pub flags: &'a AgentCliFlags,
    pub user_agent: Option<&'a AgentSelectionConfig>,
    pub catalog: &'a Catalog,
    pub platform: &'a str,
    pub cwd: &'a Path,
    pub project_root: &'a Path,
    pub sandbox_name: &'a str,
    pub manifest_sandbox_name: &'a str,
}

/// Context needed by `status` / `check_agent_staleness` to format remedies cleanly.
pub struct RemedyTarget<'a> {
    pub cwd: &'a Path,
    pub project_root: &'a Path,
    pub sandbox_name: &'a str,
    pub manifest_sandbox_name: &'a str,
}

/// Resolves the sandbox's next [`AgentMetaState`] according to the deterministic
/// state machine, auth-mode precedence, recreation, and `--agent-upgrade` rules.
pub fn resolve_selection(
    ctx: &SelectionContext<'_>,
) -> Result<SelectionOutcome, AgentPackageError> {
    ctx.flags.validate(ctx.recreate, ctx.user_agent)?;

    let Some(existing_meta) = ctx.existing_meta else {
        // Brand-new sandbox (no Meta on disk).
        if ctx.flags.agent_upgrade {
            return Err(AgentPackageError::Config(
                "`--agent-upgrade` requires an existing sandbox with a recorded agent".to_string(),
            ));
        }
        if ctx.flags.no_agent {
            return Ok(SelectionOutcome {
                next_state: AgentMetaState::Disabled,
                upgrade_diff: None,
                auth_transition: None,
            });
        }
        if let Some(ref name) = ctx.flags.agent {
            let rec = resolve_target_recipe(ctx, name, None, "flag", None)?;
            return Ok(SelectionOutcome {
                next_state: AgentMetaState::Selected(Box::new(rec)),
                upgrade_diff: None,
                auth_transition: None,
            });
        }
        if let Some(ua) = ctx.user_agent {
            let rec = resolve_target_recipe(ctx, &ua.name, ua.version.as_deref(), "config", None)?;
            return Ok(SelectionOutcome {
                next_state: AgentMetaState::Selected(Box::new(rec)),
                upgrade_diff: None,
                auth_transition: None,
            });
        }
        if ctx.flags.agent_auth.is_some() {
            return Err(AgentPackageError::Config(
                "`--agent-auth` requires an agent recipe via `--agent` or `[agent]`".to_string(),
            ));
        }
        return Ok(SelectionOutcome {
            next_state: AgentMetaState::Unset,
            upgrade_diff: None,
            auth_transition: None,
        });
    };

    let recorded = &existing_meta.agent_state;

    // 1. `--agent-upgrade` (implies `--recreate`).
    if ctx.flags.agent_upgrade {
        let AgentMetaState::Selected(old) = recorded else {
            return Err(AgentPackageError::Config(
                "`--agent-upgrade` requires a sandbox with a recorded agent selection".to_string(),
            ));
        };
        let mut new_rec = resolve_target_recipe(
            ctx,
            &old.recipe,
            old.requested_version.as_deref(),
            &old.selection_provenance,
            Some(old),
        )?;
        // Preserve `requested_version` semantics as recorded.
        new_rec.requested_version = old.requested_version.clone();
        let diff = UpgradeDiff::between(old, &new_rec);
        let auth_transition = same_recipe_transition(old, &new_rec, ctx.platform);
        return Ok(SelectionOutcome {
            next_state: AgentMetaState::Selected(Box::new(new_rec)),
            upgrade_diff: Some(diff),
            auth_transition,
        });
    }

    // 2. No explicit selection flags (`plain up` / `auto-up` / plain `up --recreate`).
    if !ctx.flags.has_selector() {
        return match recorded {
            AgentMetaState::Selected(old) => Ok(SelectionOutcome {
                next_state: AgentMetaState::Selected(old.clone()),
                upgrade_diff: None,
                auth_transition: None,
            }),
            AgentMetaState::Disabled => Ok(SelectionOutcome {
                next_state: AgentMetaState::Disabled,
                upgrade_diff: None,
                auth_transition: None,
            }),
            AgentMetaState::Unset => {
                if ctx.recreate
                    && let Some(ua) = ctx.user_agent
                {
                    let rec = resolve_target_recipe(
                        ctx,
                        &ua.name,
                        ua.version.as_deref(),
                        "config",
                        None,
                    )?;
                    return Ok(SelectionOutcome {
                        next_state: AgentMetaState::Selected(Box::new(rec)),
                        upgrade_diff: None,
                        auth_transition: None,
                    });
                }
                Ok(SelectionOutcome {
                    next_state: AgentMetaState::Unset,
                    upgrade_diff: None,
                    auth_transition: None,
                })
            }
        };
    }

    // 3. Explicit selector on existing sandbox.
    let target = if ctx.flags.no_agent {
        AgentMetaState::Disabled
    } else if let Some(ref name) = ctx.flags.agent {
        let old_opt = match recorded {
            AgentMetaState::Selected(old) => Some(old.as_ref()),
            _ => None,
        };
        let rec = resolve_target_recipe(ctx, name, None, "flag", old_opt)?;
        AgentMetaState::Selected(Box::new(rec))
    } else if ctx.flags.agent_from_config {
        let ua = ctx
            .user_agent
            .expect("validate checked user_agent.is_some()");
        let rec = resolve_target_recipe(ctx, &ua.name, ua.version.as_deref(), "config", None)?;
        AgentMetaState::Selected(Box::new(rec))
    } else {
        // Only `--agent-auth` was passed on existing sandbox.
        let AgentMetaState::Selected(old) = recorded else {
            return Err(AgentPackageError::Config(
                "`--agent-auth` cannot select a mode on a sandbox with no agent (pass `--agent <recipe>` or `--agent-from-config` with `--recreate`)".to_string(),
            ));
        };
        let auth_mode = ctx
            .flags
            .agent_auth
            .as_deref()
            .expect("has_selector implied agent_auth");
        let resolved =
            resolve_with_fallback_snapshot(old, Some(auth_mode), ctx.catalog, ctx.platform)?;
        let rec = recorded_from_resolved(
            resolved,
            old.requested_version.clone(),
            old.selection_provenance.clone(),
        );
        AgentMetaState::Selected(Box::new(rec))
    };

    if !ctx.recreate {
        if selections_match(recorded, &target) {
            return Ok(SelectionOutcome {
                next_state: recorded.clone(),
                upgrade_diff: None,
                auth_transition: None,
            });
        }
        let mut flags_str = ctx.flags.selector_flag_args();
        flags_str.push("--recreate".to_string());
        let flag_refs: Vec<&str> = flags_str.iter().map(String::as_str).collect();
        let remedy = format_up_remedy(
            ctx.cwd,
            ctx.project_root,
            ctx.sandbox_name,
            ctx.manifest_sandbox_name,
            &flag_refs,
        );
        return Err(AgentPackageError::Config(format!(
            "changing the agent selection on an existing sandbox requires recreation; run: {remedy}"
        )));
    }

    let auth_transition = match (recorded, &target) {
        (AgentMetaState::Selected(old), AgentMetaState::Selected(new_rec)) => {
            same_recipe_transition(old, new_rec, ctx.platform)
        }
        _ => None,
    };

    Ok(SelectionOutcome {
        next_state: target,
        upgrade_diff: None,
        auth_transition,
    })
}

fn resolve_target_recipe(
    ctx: &SelectionContext<'_>,
    recipe_name: &str,
    explicit_version: Option<&str>,
    provenance: &str,
    existing_recorded: Option<&RecordedAgent>,
) -> Result<RecordedAgent, AgentPackageError> {
    let same_config_recipe = ctx.user_agent.filter(|ua| ua.name == recipe_name);
    let requested_version: Option<String> = explicit_version
        .map(str::to_string)
        .or_else(|| same_config_recipe.and_then(|ua| ua.version.clone()));

    let loaded = ctx
        .catalog
        .find(recipe_name, requested_version.as_deref())?;
    let auth_mode = select_auth_mode(
        loaded,
        existing_recorded,
        ctx.flags.agent_from_config,
        ctx.flags.agent_auth.as_deref(),
        ctx.user_agent,
    );
    let resolved = loaded.resolve(ctx.platform, Some(&auth_mode))?;
    Ok(recorded_from_resolved(
        resolved,
        requested_version,
        provenance.to_string(),
    ))
}

/// Deterministic auth mode precedence for recipe `loaded`:
/// 1) explicit `--agent-auth`;
/// 2) `Meta`'s recorded `auth_mode` iff `Meta` already records the same recipe
///    AND `--agent-from-config` was NOT passed;
/// 3) user config `[agent] auth` when `[agent]` names this recipe;
/// 4) recipe `default_auth`.
pub fn select_auth_mode(
    loaded: &LoadedRecipe,
    existing_recorded: Option<&RecordedAgent>,
    agent_from_config: bool,
    flag_auth: Option<&str>,
    user_agent: Option<&AgentSelectionConfig>,
) -> String {
    if let Some(m) = flag_auth {
        return m.to_string();
    }
    if !agent_from_config
        && let Some(rec) = existing_recorded
        && rec.recipe == loaded.name
    {
        return rec.auth_mode.clone();
    }
    if let Some(ua) = user_agent
        && ua.name == loaded.name
        && let Some(ref m) = ua.auth
    {
        return m.clone();
    }
    loaded.default_auth.clone()
}

fn resolve_with_fallback_snapshot(
    old: &RecordedAgent,
    auth_mode: Option<&str>,
    catalog: &Catalog,
    platform: &str,
) -> Result<ResolvedRecipe, AgentPackageError> {
    if let Ok(loaded) = catalog.find(&old.recipe, Some(&old.resolved_version)) {
        return loaded.resolve(platform, auth_mode);
    }
    let mut snap = old.resolved_recipe.clone();
    if let Some(m) = auth_mode {
        if m == snap.auth_mode {
            return Ok(snap);
        }
        return Err(AgentPackageError::Config(format!(
            "recorded recipe `{}` ({}) is no longer in the catalog to switch auth mode to `{m}`",
            old.recipe, old.resolved_version
        )));
    }
    snap.platform = platform.to_string();
    Ok(snap)
}

fn recorded_from_resolved(
    resolved: ResolvedRecipe,
    requested_version: Option<String>,
    selection_provenance: String,
) -> RecordedAgent {
    let object_id = resolved.object_id();
    let recipe_digest = resolved.recipe_digest();
    RecordedAgent {
        recipe: resolved.name.clone(),
        requested_version,
        resolved_version: resolved.version.clone(),
        auth_mode: resolved.auth_mode.clone(),
        source: resolved.source.display_label(),
        selection_provenance,
        protocol_version: AGENT_PROTOCOL_VERSION,
        object_id,
        recipe_digest,
        resolved_recipe: resolved,
    }
}

fn selections_match(a: &AgentMetaState, b: &AgentMetaState) -> bool {
    match (a, b) {
        (AgentMetaState::Unset, AgentMetaState::Unset)
        | (AgentMetaState::Disabled, AgentMetaState::Disabled) => true,
        (AgentMetaState::Selected(ra), AgentMetaState::Selected(rb)) => {
            ra.recipe == rb.recipe
                && ra.resolved_version == rb.resolved_version
                && ra.auth_mode == rb.auth_mode
                && ra.object_id == rb.object_id
                && ra.recipe_digest == rb.recipe_digest
        }
        _ => false,
    }
}

fn same_recipe_transition(
    old: &RecordedAgent,
    new_rec: &RecordedAgent,
    platform: &str,
) -> Option<AuthModeTransition> {
    if old.recipe == new_rec.recipe && old.auth_mode != new_rec.auth_mode {
        Some(AuthModeTransition {
            recipe: old.recipe.clone(),
            old_mode: old.auth_mode.clone(),
            new_mode: new_rec.auth_mode.clone(),
            old_state: old.resolved_recipe.auth.state.get(platform).cloned(),
        })
    } else {
        None
    }
}

/// Updates `mode1_recipes` cumulatively across `up` / `--recreate` / `--no-agent`
/// / recipe switches. Entries are never dropped until `rm`.
pub fn update_mode1_recipes(
    existing: &BTreeMap<String, Vec<String>>,
    next_state: &AgentMetaState,
) -> BTreeMap<String, Vec<String>> {
    let mut updated = existing.clone();
    if let AgentMetaState::Selected(rec) = next_state {
        updated.insert(rec.recipe.clone(), rec.resolved_recipe.state_paths.clone());
    }
    updated
}

/// Finds recorded state paths from previously used Mode 1 recipes that still
/// exist in `sandbox_home` (`--no-agent` or recipe switch), without following
/// symlinks.
pub fn retained_mode1_state_paths(
    mode1_recipes: &BTreeMap<String, Vec<String>>,
    active_recipe: Option<&str>,
    sandbox_home: &Path,
) -> Vec<(String, String)> {
    let mut found = Vec::new();
    for (recipe, paths) in mode1_recipes {
        if active_recipe == Some(recipe.as_str()) {
            continue;
        }
        for rel in paths {
            let p = sandbox_home.join(rel);
            if std::fs::symlink_metadata(&p).is_ok() {
                found.push((recipe.clone(), rel.clone()));
            }
        }
    }
    found
}

/// Formats the single `up` disclosure line naming every retained Mode 1 state path.
pub fn format_retained_state_line(retained: &[(String, String)]) -> Option<String> {
    if retained.is_empty() {
        return None;
    }
    let items: Vec<String> = retained
        .iter()
        .map(|(recipe, rel)| format!("{rel} ({recipe})"))
        .collect();
    Some(format!(
        "devcroft: retained agent state in sandbox HOME (project processes can still read it): {}",
        items.join(", ")
    ))
}

/// Staleness & config-drift status reported by `status` for a recorded agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentStaleness {
    pub stale: bool,
    pub recipe_removed: bool,
    pub default_differs: bool,
    pub upgrade_command: String,
    pub adopt_default_command: String,
}

/// Compares a recorded agent's `recipe_digest` against re-resolving the recorded
/// selection in `catalog`, and detects global `[agent]` default drift.
pub fn check_agent_staleness(
    recorded: &RecordedAgent,
    catalog: &Catalog,
    user_agent: Option<&AgentSelectionConfig>,
    target: &RemedyTarget<'_>,
) -> AgentStaleness {
    let upgrade_command = format_up_remedy(
        target.cwd,
        target.project_root,
        target.sandbox_name,
        target.manifest_sandbox_name,
        &["--recreate", "--agent-upgrade"],
    );
    let adopt_default_command = format_up_remedy(
        target.cwd,
        target.project_root,
        target.sandbox_name,
        target.manifest_sandbox_name,
        &["--agent-from-config", "--recreate"],
    );

    let (stale, recipe_removed) =
        match catalog.find(&recorded.recipe, recorded.requested_version.as_deref()) {
            Err(_) => (false, true),
            Ok(loaded) => match loaded.resolve(
                &recorded.resolved_recipe.platform,
                Some(&recorded.auth_mode),
            ) {
                Err(_) => (false, true),
                Ok(re_resolved) => (re_resolved.recipe_digest() != recorded.recipe_digest, false),
            },
        };

    let default_differs = match user_agent {
        None => false,
        Some(ua) => {
            ua.name != recorded.recipe
                || ua
                    .version
                    .as_deref()
                    .is_some_and(|v| v != recorded.resolved_version)
                || ua.auth.as_deref().is_some_and(|a| a != recorded.auth_mode)
        }
    };

    AgentStaleness {
        stale,
        recipe_removed,
        default_differs,
        upgrade_command,
        adopt_default_command,
    }
}

/// Formats a copyable `up` command, prefixing `cd <quoted project_root> && `
/// whenever canonical `cwd`'s nearest manifest root differs from canonical
/// `project_root`, and adding `--name <n>` whenever `sandbox_name != manifest_sandbox_name`.
pub fn format_up_remedy(
    cwd: &Path,
    project_root: &Path,
    sandbox_name: &str,
    manifest_sandbox_name: &str,
    flags: &[&str],
) -> String {
    let canon_project = project_root
        .canonicalize()
        .unwrap_or_else(|_| project_root.to_path_buf());
    let canon_cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    let discovered_root = discover(&canon_cwd)
        .ok()
        .and_then(|manifest_path| manifest_path.parent().map(Path::to_path_buf))
        .map(|p| p.canonicalize().unwrap_or(p));

    let needs_cd = discovered_root.as_ref() != Some(&canon_project);
    let mut parts = Vec::new();
    if needs_cd {
        parts.push(format!(
            "cd {} &&",
            shell_quote(&canon_project.to_string_lossy())
        ));
    }
    parts.push("devcroft".to_string());
    parts.push("up".to_string());
    if sandbox_name != manifest_sandbox_name {
        parts.push("--name".to_string());
        parts.push(shell_quote(sandbox_name));
    }
    for flag in flags {
        parts.push((*flag).to_string());
    }
    parts.join(" ")
}

fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_./:=@".contains(&b))
    {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}
