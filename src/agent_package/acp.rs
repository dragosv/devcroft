//! `devcroft agent acp`: attach an editor's ACP client to a sandbox that is
//! already running, starting nothing (`add-agent-editor-acp`).
//!
//! Planning is a pure function of the resolved target, the recorded `Meta`
//! and the sandbox's [`Liveness`], so every refusal is decided before any
//! connection and tested without a keeper.

use std::path::Path;

use crate::config::UserConfig;
use crate::lifecycle::{AgentMetaState, Liveness, RecordedAgent, required_keeper_protocol};

use super::AgentPackageError;
use super::catalog::Catalog;
use super::recipe::ResolvedRecipe;
use super::run::resolve_entrypoint_argv;
use super::selection::{check_agent_staleness, format_up_remedy};
use super::target::ResolvedTarget;

/// How long an ACP session may run after the client closes `stdin`, before
/// devcroft closes the connection and the keeper ends its process group.
pub const ACP_EOF_GRACE: std::time::Duration = std::time::Duration::from_secs(3);

/// The editors `agent acp --print-config` knows a configuration for.
pub const ACP_EDITORS: &[&str] = &["zed"];

/// What `agent acp` attaches to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpAttach {
    /// The agent the running sandbox recorded.
    pub recorded: Box<RecordedAgent>,
    /// One `stderr` line when the recorded recipe is older than the
    /// catalog's: the sandbox still runs it.
    pub stale_note: Option<String>,
}

/// Decides whether `agent acp [<recipe>]` attaches, and to what, or refuses
/// with the exact command to run. Never starts, recreates or downloads
/// anything, and never runs a credential command.
pub fn plan_agent_acp(
    target: &ResolvedTarget,
    cli_recipe: Option<&str>,
    cwd: &Path,
    user_config: &UserConfig,
    catalog: &Catalog,
    liveness: Liveness,
) -> Result<AcpAttach, AgentPackageError> {
    let remedy = target.remedy_target(cwd);
    let up = |flags: &[&str]| {
        format_up_remedy(
            remedy.cwd,
            remedy.project_root,
            remedy.sandbox_name,
            remedy.manifest_sandbox_name,
            flags,
        )
    };
    let Some(meta) = &target.meta else {
        let (recipe, from_cli) = match (cli_recipe, user_config.agent.as_ref()) {
            (Some(r), _) => (r.to_string(), true),
            (None, Some(sel)) => (sel.name.clone(), false),
            (None, None) => {
                return Err(AgentPackageError::Config(
                    "no agent recipe selected: pass `devcroft agent acp <recipe>` or configure \
                     `[agent]` in your user configuration"
                        .to_string(),
                ));
            }
        };
        let loaded = catalog.find(&recipe, None)?;
        if !(loaded.acp && loaded.entrypoints.acp.is_some()) {
            return Err(no_acp(&recipe));
        }
        let cmd = if from_cli {
            up(&["--agent", &recipe])
        } else {
            up(&[])
        };
        return Err(AgentPackageError::Config(format!(
            "sandbox `{}` is not up; `agent acp` starts nothing. Bring it up from a terminal \
             first:\n  {cmd}",
            target.sandbox_name
        )));
    };
    let rec = match &meta.agent_state {
        AgentMetaState::Unset | AgentMetaState::Disabled => {
            let chosen = cli_recipe.or(user_config.agent.as_ref().map(|a| a.name.as_str()));
            let cmd = match chosen {
                Some(r) => up(&["--recreate", "--agent", r]),
                None => up(&["--recreate"]),
            };
            let why = match &meta.agent_state {
                AgentMetaState::Disabled => "is opted out (`--no-agent`)",
                _ => "has no recorded agent",
            };
            return Err(AgentPackageError::Config(format!(
                "sandbox `{}` {why}; recreate it with:\n  {cmd}",
                target.sandbox_name
            )));
        }
        AgentMetaState::Selected(rec) => rec,
    };
    if let Some(r) = cli_recipe
        && r != rec.recipe
    {
        return Err(AgentPackageError::Config(format!(
            "sandbox `{}` runs recorded agent `{}` (not `{r}`); recreate it to switch agents:\n  {}",
            target.sandbox_name,
            rec.recipe,
            up(&["--recreate", "--agent", r])
        )));
    }
    check_acp_recipe(&rec.recipe, &rec.resolved_recipe)?;
    match liveness {
        Liveness::Down => {
            return Err(AgentPackageError::Config(format!(
                "sandbox `{}` is not running; `agent acp` starts nothing. Bring it up from a \
                 terminal first:\n  {}",
                target.sandbox_name,
                up(&[])
            )));
        }
        Liveness::Preparing => {
            return Err(AgentPackageError::Config(format!(
                "sandbox `{}` is being prepared or changed by another devcroft command; wait \
                 for it to finish, and check with:\n  devcroft status {}",
                target.sandbox_name, target.sandbox_name
            )));
        }
        Liveness::Running => {}
    }
    if meta.keeper_protocol_version
        < required_keeper_protocol(&rec.resolved_recipe.requires.temp_env)
    {
        return Err(AgentPackageError::Config(format!(
            "sandbox `{}` is running an older keeper that does not support this agent's launch \
             variables; recreate it with:\n  {}",
            target.sandbox_name,
            up(&["--recreate"])
        )));
    }
    let staleness = check_agent_staleness(rec, catalog, user_config.agent.as_ref(), &remedy);
    let stale_note = staleness.stale.then(|| {
        format!(
            "sandbox `{}` runs an older recipe for `{}` than this devcroft carries; it keeps \
             running it. Upgrade with: {}",
            target.sandbox_name, rec.recipe, staleness.upgrade_command
        )
    });
    Ok(AcpAttach {
        recorded: rec.clone(),
        stale_note,
    })
}

/// Refuses a recipe that declares no ACP endpoint, or whose broker needs
/// its endpoint as an argument: `endpoint_args` and `[launch] args` belong
/// to the interactive entrypoint, and the ACP entrypoint runs exactly as
/// declared.
pub fn check_acp_recipe(recipe: &str, resolved: &ResolvedRecipe) -> Result<(), AgentPackageError> {
    if !(resolved.acp && resolved.entrypoints.acp.is_some()) {
        return Err(no_acp(recipe));
    }
    if resolved
        .auth
        .broker
        .as_ref()
        .is_some_and(|b| !b.endpoint_args.is_empty())
    {
        return Err(AgentPackageError::Config(format!(
            "recipe `{recipe}` passes its broker endpoint as an argument, which its ACP \
             entrypoint doesn't take; use it from a terminal: devcroft agent run {recipe}"
        )));
    }
    Ok(())
}

fn no_acp(recipe: &str) -> AgentPackageError {
    AgentPackageError::Config(format!(
        "recipe `{recipe}` has no ACP endpoint; use it from a terminal: devcroft agent run {recipe}"
    ))
}

/// Resolves the recorded recipe's ACP entrypoint to an absolute executable
/// inside `content_dir` and its arguments, exactly as declared.
pub fn resolve_acp_argv(
    content_dir: &Path,
    recorded: &RecordedAgent,
) -> Result<(String, Vec<String>), AgentPackageError> {
    check_acp_recipe(&recorded.recipe, &recorded.resolved_recipe)?;
    let entry = recorded
        .resolved_recipe
        .entrypoints
        .acp
        .as_deref()
        .unwrap_or_default();
    resolve_entrypoint_argv(content_dir, recorded, entry, "ACP", &[])
}

/// The `agent_servers` entry for Zed's `settings.json` that runs
/// `agent acp <recipe> --sandbox <sandbox>` through `devcroft_exe`, an
/// absolute path, so a GUI-launched editor needs neither `PATH` nor a
/// particular working directory.
pub fn zed_config(devcroft_exe: &Path, recipe: &str, sandbox: &str) -> String {
    let id = format!("devcroft {recipe} ({sandbox})");
    let value = serde_json::json!({
        "agent_servers": {
            id: {
                "type": "custom",
                "command": devcroft_exe.to_string_lossy(),
                "args": ["agent", "acp", recipe, "--sandbox", sandbox],
                "env": {},
            }
        }
    });
    let mut out = serde_json::to_string_pretty(&value).unwrap_or_default();
    out.push('\n');
    out
}
