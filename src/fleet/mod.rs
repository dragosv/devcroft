//! `add-linux-agent-fleet`, first implemented slice.
//!
//! Fleet's full shape — a supervisor owning N agents, each with its own
//! git clone, cgroup scope, namespace set, service stack and SSH
//! endpoint — is a large change still mostly unbuilt (see that change's
//! tasks.md). What lives here is the piece its `service-ports`
//! capability depends on and nothing else does: giving an agent its own
//! network namespace, so N agents can each bind the same declared port
//! without colliding.
//!
//! Built first because the D5 spike established it is *independently*
//! deliverable. Fleet's open question is how an agent gets connectivity
//! *out* of its namespace (pasta versus slirp4netns), which needs a
//! `/dev/net/tun` this devcontainer does not have. Port isolation needs
//! none of that — verified by measurement, not argument. So this slice
//! ships while D5 stays open, and an agent built on it today is fully
//! network-isolated except its own loopback, which is a safe default
//! rather than a half-finished one.
//!
//! `mount` and `cgroup` followed on the same reasoning: each is a
//! primitive the supervisor will call, testable before it exists. `cgroup`
//! is D6's resource control, minus finding the delegated root, which is
//! systemd's half. `init` is D2's helper, which puts the other three
//! together for one agent, and `supervisor` runs N of them by ID.

#[cfg(target_os = "linux")]
pub mod cgroup;
#[cfg(target_os = "linux")]
pub mod closure;
#[cfg(target_os = "linux")]
pub mod commands;
#[cfg(target_os = "linux")]
pub mod init;
#[cfg(target_os = "linux")]
pub mod lifeline;
pub mod mount;
pub mod netns;
#[cfg(target_os = "linux")]
pub mod project;
pub mod report;
#[cfg(target_os = "linux")]
pub mod supervisor;
#[cfg(target_os = "linux")]
pub mod task;

/// Validates `[agent]` from user configuration (either explicit TOML `text` or
/// `load_user_agent_only` when `None`), ignoring all other user config sections.
/// When a recipe is selected, returns the single warning noting that `fleet`
/// does not run agent recipes yet and naming the fallback (`fleet run`).
pub fn check_agent_selection_warning_from(
    text: Option<&str>,
) -> Result<Option<String>, crate::config::ConfigError> {
    let agent = match text {
        Some(raw) => crate::config::parse_user_agent_only(raw)?,
        None => crate::config::load_user_agent_only()?,
    };
    Ok(agent.map(|sel| {
        format!(
            "agent recipe `{}` is selected in your user configuration, but fleet does not run agent recipes yet; \
             fallback: agents start without `{}` and `fleet run` runs the commands it is given",
            sel.name, sel.name
        )
    }))
}

/// Validates `[agent]` in the user configuration file on disk and returns
/// any warning for `fleet up`.
pub fn check_agent_selection_warning() -> Result<Option<String>, crate::config::ConfigError> {
    check_agent_selection_warning_from(None)
}
