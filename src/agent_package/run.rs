//! Interactive `devcroft agent run` preflight planning, recorded-recipe
//! re-materialization, and absolute entrypoint resolution (`add-agent-packages`
//! Task 3.1).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::config::UserConfig;
use crate::lifecycle::{AgentMetaState, RecordedAgent, required_keeper_protocol};

use super::AgentPackageError;
use super::abi::HostPlatform;
use super::catalog::Catalog;
use super::recipe::object_argument;
use super::selection::{AgentCliFlags, format_up_remedy, select_auth_mode};
use super::store::{AgentStore, MaterializeOptions, MaterializedAgent};
use super::target::ResolvedTarget;

/// Planned execution strategy for `devcroft agent run`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentRunAction {
    /// No `Meta` exists yet; start the sandbox via `up` with these flags.
    StartFresh { up_flags: AgentCliFlags },
    /// `Meta` records the matching agent and the sandbox is currently stopped; start it.
    StartStopped,
    /// Sandbox is already healthy with the matching recorded agent.
    UseHealthy { recorded: Box<RecordedAgent> },
}

/// Validates and decides how `devcroft agent run [<recipe>]` proceeds BEFORE
/// any download, provider resolution, or keeper spawn.
pub fn plan_agent_run(
    target: &ResolvedTarget,
    cli_recipe: Option<&str>,
    cwd: &Path,
    user_config: &UserConfig,
    catalog: &Catalog,
    host: &HostPlatform,
    healthy: bool,
) -> Result<AgentRunAction, AgentPackageError> {
    match &target.meta {
        None => {
            if let Some(recipe) = cli_recipe {
                let loaded = catalog.find(recipe, None)?;
                let mode = select_auth_mode(loaded, None, false, None, user_config.agent.as_ref());
                let resolved = loaded.resolve(&host.platform_id, Some(&mode))?;
                super::abi::check_host_compatibility(&resolved, host)?;
                Ok(AgentRunAction::StartFresh {
                    up_flags: AgentCliFlags {
                        agent: Some(recipe.to_string()),
                        ..AgentCliFlags::default()
                    },
                })
            } else if let Some(sel) = &user_config.agent {
                let loaded = catalog.find(&sel.name, sel.version.as_deref())?;
                let mode = select_auth_mode(loaded, None, false, None, Some(sel));
                let resolved = loaded.resolve(&host.platform_id, Some(&mode))?;
                super::abi::check_host_compatibility(&resolved, host)?;
                Ok(AgentRunAction::StartFresh {
                    up_flags: AgentCliFlags::default(),
                })
            } else {
                Err(AgentPackageError::Config(
                    "no agent recipe selected: pass `devcroft agent run <recipe>` or configure `[agent]` in your user configuration"
                        .to_string(),
                ))
            }
        }
        Some(meta) => {
            let remedy_target = target.remedy_target(cwd);
            match &meta.agent_state {
                AgentMetaState::Unset | AgentMetaState::Disabled => {
                    let chosen = cli_recipe.or(user_config.agent.as_ref().map(|a| a.name.as_str()));
                    let cmd = if let Some(r) = chosen {
                        format_up_remedy(
                            remedy_target.cwd,
                            remedy_target.project_root,
                            remedy_target.sandbox_name,
                            remedy_target.manifest_sandbox_name,
                            &["--recreate", "--agent", r],
                        )
                    } else {
                        format_up_remedy(
                            remedy_target.cwd,
                            remedy_target.project_root,
                            remedy_target.sandbox_name,
                            remedy_target.manifest_sandbox_name,
                            &["--recreate", "--agent", "<recipe>"],
                        )
                    };
                    let why = match &meta.agent_state {
                        AgentMetaState::Disabled => "is opted out (`--no-agent`)",
                        _ => "has no recorded agent",
                    };
                    Err(AgentPackageError::Config(format!(
                        "sandbox `{}` {why}; recreate it with:\n  {cmd}",
                        target.sandbox_name
                    )))
                }
                AgentMetaState::Selected(rec) => {
                    if let Some(r) = cli_recipe
                        && r != rec.recipe
                    {
                        let cmd = format_up_remedy(
                            remedy_target.cwd,
                            remedy_target.project_root,
                            remedy_target.sandbox_name,
                            remedy_target.manifest_sandbox_name,
                            &["--recreate", "--agent", r],
                        );
                        return Err(AgentPackageError::Config(format!(
                            "sandbox `{}` runs recorded agent `{}` (not `{r}`); recreate it to switch agents:\n  {cmd}",
                            target.sandbox_name, rec.recipe
                        )));
                    }
                    if healthy {
                        if meta.keeper_protocol_version
                            < required_keeper_protocol(&rec.resolved_recipe.requires.temp_env)
                        {
                            let cmd = format_up_remedy(
                                remedy_target.cwd,
                                remedy_target.project_root,
                                remedy_target.sandbox_name,
                                remedy_target.manifest_sandbox_name,
                                &["--recreate"],
                            );
                            return Err(AgentPackageError::Config(format!(
                                "sandbox `{}` is running an older keeper that does not support this agent's launch variables; recreate it with:\n  {cmd}",
                                target.sandbox_name
                            )));
                        }
                        Ok(AgentRunAction::UseHealthy {
                            recorded: rec.clone(),
                        })
                    } else {
                        Ok(AgentRunAction::StartStopped)
                    }
                }
            }
        }
    }
}

/// Builds the per-launch environment map (`[launch.env]`, then the recipe's
/// `shell_env` names set to `agent_shell`, the path `up` recorded) and list of
/// inherited/activation variables to remove (`reserved_env` + authorized
/// `[agent] strip_runtime_env`) for an `agent run` session.
pub fn build_agent_launch_env(
    recorded: &RecordedAgent,
    stripped_runtime_env: &[String],
    agent_shell: Option<&str>,
) -> (BTreeMap<String, String>, Vec<String>) {
    let mut env = recorded.resolved_recipe.launch_env.clone();
    if let Some(shell) = agent_shell {
        for var in &recorded.resolved_recipe.requires.shell_env {
            env.insert(var.clone(), shell.to_owned());
        }
    }
    let mut unset = Vec::new();
    for var in &recorded.resolved_recipe.reserved_env {
        if !unset.contains(var) {
            unset.push(var.clone());
        }
    }
    for var in stripped_runtime_env {
        if recorded.resolved_recipe.requires.runtime_env.contains(var) && !unset.contains(var) {
            unset.push(var.clone());
        }
    }
    (env, unset)
}

/// Ensures the agent object referenced by `recorded` exists under `store`,
/// printing progress to `stderr` and materializing from `recorded.resolved_recipe`
/// when missing (even if that recipe no longer appears in the current catalog).
pub fn ensure_recorded_materialized(
    store: &AgentStore,
    recorded: &RecordedAgent,
    opts: &MaterializeOptions,
) -> Result<(PathBuf, Option<MaterializedAgent>), AgentPackageError> {
    let content_dir = store.root().join(&recorded.object_id).join("content");
    let expected_exe = recorded
        .resolved_recipe
        .entrypoints
        .interactive
        .first()
        .map(|rel| content_dir.join(rel));
    if content_dir.is_dir() && expected_exe.as_ref().is_some_and(|p| p.exists()) {
        check_qualified_object(recorded, &store.root().join(&recorded.object_id))?;
        return Ok((content_dir, None));
    }

    eprintln!(
        "devcroft: materializing agent `{}` ({})...",
        recorded.recipe, recorded.resolved_version
    );
    let mat = store.materialize(recorded.resolved_recipe.clone(), opts)?;
    check_qualified_object(recorded, &mat.object_dir)?;
    if let Some(line) = recorded.resolved_recipe.resign_disclosure() {
        eprintln!("devcroft: note: {line}");
    }
    let dir = mat.content_dir.clone();
    Ok((dir, Some(mat)))
}

/// A qualified row names the bytes it measured: for an embedded recipe whose
/// object is re-signed, the object's store receipt must be the
/// `object_digest` of a qualified row (`add-agent-adhoc-resign` D5). `up`
/// and `agent run` both call this before the agent can start, whether the
/// object was just built or found in the store. A user recipe isn't gated by
/// the record, and one that doesn't re-sign has nothing to compare.
///
/// # Errors
///
/// [`AgentPackageError::Config`] naming both digests when they differ, or
/// the record can't be read; [`AgentPackageError::Provider`] when the
/// receipt can't be read.
pub fn check_qualified_object(
    recorded: &RecordedAgent,
    object_dir: &Path,
) -> Result<(), AgentPackageError> {
    if recorded.source != super::recipe::RecipeSource::Embedded.display_label()
        || !recorded.resolved_recipe.resigns()
    {
        return Ok(());
    }
    let receipt = object_dir.join(crate::provider::artifacts::RECEIPT);
    let digest = std::fs::read_to_string(&receipt)
        .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", receipt.display())))?;
    crate::agent_qualification::QualificationRecord::embedded()
        .map_err(|e| AgentPackageError::Config(format!("reading qualification record: {e}")))?
        .check_object_digest(
            &recorded.recipe,
            &recorded.resolved_version,
            &recorded.resolved_recipe.platform,
            crate::agent_qualification::LaunchPath::AgentRun,
            &recorded.auth_mode,
            &format!("sha256:{}", digest.trim()),
        )
        .map_err(AgentPackageError::Config)
}

/// The arguments `[auth.<mode>.broker] endpoint_args` adds to the agent's
/// `argv`, each `{endpoint}` replaced by the URL `up` gave the sandbox under
/// the broker's `endpoint_env` (`add-agent-recipe-matrix` D3). It is the
/// same `proxy::broker_endpoint` of the proxy port and the broker's index in
/// `brokers`, `Meta::brokers` in the order `up` recorded and exported them. Empty when
/// the recipe's mode declares none.
///
/// # Errors
///
/// [`AgentPackageError::Config`] when the sandbox records no proxy or no
/// broker for the recipe's `endpoint_env`: it was brought up without it, and
/// `up --recreate` gives it one.
pub fn broker_endpoint_args(
    recorded: &RecordedAgent,
    brokers: &[crate::config::BrokerDecl],
    proxy_port: Option<u16>,
) -> Result<Vec<String>, AgentPackageError> {
    let Some(broker) = &recorded.resolved_recipe.auth.broker else {
        return Ok(Vec::new());
    };
    if broker.endpoint_args.is_empty() {
        return Ok(Vec::new());
    }
    let missing = || {
        AgentPackageError::Config(format!(
            "recipe `{}` passes its broker endpoint as an argument, but this sandbox \
             records no broker for `{}`; recreate it with `devcroft up --recreate`",
            recorded.recipe, broker.endpoint_env
        ))
    };
    let index = brokers
        .iter()
        .position(|b| b.endpoint_env == broker.endpoint_env)
        .ok_or_else(missing)?;
    let port = proxy_port.ok_or_else(missing)?;
    let endpoint = crate::proxy::broker_endpoint(port, &crate::proxy::broker_prefix(index));
    Ok(broker
        .endpoint_args
        .iter()
        .map(|a| a.replace(super::recipe::ENDPOINT_PLACEHOLDER, &endpoint))
        .collect())
}

/// The arguments `agent run` puts after the interactive entrypoint: the
/// recipe's literal `[launch] args`, then its broker `endpoint_args` (from
/// [`broker_endpoint_args`]), then the user's own, so a flag the user gives
/// can override a recipe default (`add-agent-recipe-matrix`).
pub fn agent_run_extra_args(
    recorded: &RecordedAgent,
    endpoint_args: Vec<String>,
    user_args: Vec<String>,
) -> Vec<String> {
    recorded
        .resolved_recipe
        .launch_args
        .iter()
        .cloned()
        .chain(endpoint_args)
        .chain(user_args)
        .collect()
}

/// Resolves the recorded recipe's interactive `argv` to an absolute executable
/// path verified to lie inside `content_dir`, appending `extra_args`.
pub fn resolve_interactive_argv(
    content_dir: &Path,
    recorded: &RecordedAgent,
    extra_args: &[String],
) -> Result<(String, Vec<String>), AgentPackageError> {
    resolve_entrypoint_argv(
        content_dir,
        recorded,
        &recorded.resolved_recipe.entrypoints.interactive,
        "interactive",
        extra_args,
    )
}

/// Resolves `entrypoint` (a recorded recipe's interactive or ACP vector)
/// to an absolute executable inside `content_dir` plus its arguments,
/// refusing one that escapes the object. An `{object}/<path>` argument
/// becomes that file's absolute path under the same check; the caller's
/// `extra_args` are passed as they are.
pub(crate) fn resolve_entrypoint_argv(
    content_dir: &Path,
    recorded: &RecordedAgent,
    entrypoint: &[String],
    which: &str,
    extra_args: &[String],
) -> Result<(String, Vec<String>), AgentPackageError> {
    let mut parts = entrypoint.iter();
    let Some(rel_exe) = parts.next() else {
        return Err(AgentPackageError::Config(format!(
            "recorded recipe `{}` has an empty {which} entrypoint",
            recorded.recipe
        )));
    };
    let canon_content = content_dir.canonicalize().map_err(|e| {
        AgentPackageError::Provider(format!(
            "agent object content directory {}: {e}",
            content_dir.display()
        ))
    })?;
    let in_object = |rel: &str| -> Result<String, AgentPackageError> {
        let path = canon_content.join(rel);
        let canon = path.canonicalize().map_err(|e| {
            AgentPackageError::Provider(format!("agent entrypoint {}: {e}", path.display()))
        })?;
        if !canon.starts_with(&canon_content) {
            return Err(AgentPackageError::Config(format!(
                "agent entrypoint `{rel}` escapes object root `{}`",
                canon_content.display()
            )));
        }
        Ok(canon.to_string_lossy().into_owned())
    };
    let exe = in_object(rel_exe)?;
    let mut args = parts
        .map(|arg| match object_argument(arg) {
            Some(rel) => in_object(rel),
            None => Ok(arg.clone()),
        })
        .collect::<Result<Vec<String>, _>>()?;
    args.extend(extra_args.iter().cloned());
    Ok((exe, args))
}
