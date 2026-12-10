//! Host-only `[agent.credentials.<recipe>] command` execution for `up`, plus
//! read-only status reporting for `doctor` (`add-agent-packages` Task 2.5).

use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use zeroize::Zeroizing;

use super::AgentPackageError;
use crate::config::UserConfig;

/// Default deadline for `[agent.credentials.<recipe>] command`.
pub const DEFAULT_CREDENTIAL_CMD_TIMEOUT: Duration = Duration::from_secs(15);

/// Read-only prerequisite status reported by `devcroft doctor` without
/// running any credential command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialStatus {
    PresentInHostEnv,
    ConfiguredNotRun,
    Missing,
}

impl fmt::Display for CredentialStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PresentInHostEnv => f.write_str("present in host environment"),
            Self::ConfiguredNotRun => f.write_str("configured (not run)"),
            Self::Missing => f.write_str("missing"),
        }
    }
}

/// Inspects host environment and user configuration for `env_var` / `recipe`
/// without executing `[agent.credentials.<recipe>] command`.
pub fn inspect_credential_status(
    env_var: &str,
    user_config: &UserConfig,
    recipe: &str,
    host_env_val: Option<&str>,
) -> CredentialStatus {
    if host_env_val.is_some_and(|v| !v.is_empty()) {
        return CredentialStatus::PresentInHostEnv;
    }
    if user_config.agent_credentials.contains_key(recipe) {
        return CredentialStatus::ConfiguredNotRun;
    }
    let _ = env_var;
    CredentialStatus::Missing
}

/// Execution parameters for [`resolve_api_key_for_up`].
#[derive(Debug, Clone)]
pub struct CredentialCmdOptions {
    pub user_home: PathBuf,
    pub timeout: Duration,
    pub stdin_is_tty: bool,
}

impl CredentialCmdOptions {
    /// Builds default options from the current process environment (`HOME`, TTY).
    pub fn from_host() -> Self {
        use std::io::IsTerminal;
        let user_home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/"));
        Self {
            user_home,
            timeout: DEFAULT_CREDENTIAL_CMD_TIMEOUT,
            stdin_is_tty: std::io::stdin().is_terminal(),
        }
    }
}

/// Resolves an `api-key` credential during `up` preflight:
/// 1. Uses `host_env_val` when set and non-empty (`!val.is_empty()`), without
///    executing the credential command.
/// 2. Otherwise runs `[agent.credentials.<recipe>] command` directly (no shell)
///    with `current_dir = user_home`, `stdin = null` off a TTY, and a deadline,
///    trims trailing `\r`/`\n`, rejects empty/whitespace output, and never
///    places the secret into error messages or logs.
pub fn resolve_api_key_for_up(
    recipe: &str,
    env_var: &str,
    host_env_val: Option<String>,
    user_config: &UserConfig,
    opts: &CredentialCmdOptions,
) -> Result<Zeroizing<String>, AgentPackageError> {
    if let Some(val) = host_env_val
        && !val.is_empty()
    {
        return Ok(Zeroizing::new(val));
    }

    let entry_name = format!("agent.credentials.{recipe}.command");
    let Some(argv) = user_config.agent_credentials.get(recipe) else {
        return Err(AgentPackageError::Config(format!(
            "`{env_var}` is unset or empty, and `{entry_name}` is not configured in the user configuration"
        )));
    };
    let (prog, args) = argv
        .split_first()
        .ok_or_else(|| AgentPackageError::Config(format!("`{entry_name}` must not be empty")))?;

    run_credential_command(
        &entry_name,
        prog,
        args,
        &opts.user_home,
        opts.timeout,
        opts.stdin_is_tty,
    )
}

fn run_credential_command(
    entry_name: &str,
    prog: &str,
    args: &[String],
    user_home: &Path,
    timeout: Duration,
    stdin_is_tty: bool,
) -> Result<Zeroizing<String>, AgentPackageError> {
    let mut cmd = Command::new(prog);
    cmd.args(args)
        .current_dir(user_home)
        .stdin(if stdin_is_tty {
            Stdio::inherit()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| {
        AgentPackageError::Config(format!("{entry_name}: failed to spawn `{prog}`: {e}"))
    })?;

    let mut stdout_pipe = child.stdout.take().expect("piped stdout");
    let mut stderr_pipe = child.stderr.take().expect("piped stderr");
    let stdout_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout_pipe.read_to_end(&mut buf);
        buf
    });
    let stderr_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr_pipe.read_to_end(&mut buf);
        buf
    });

    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if started.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = stdout_handle.join();
                    let _ = stderr_handle.join();
                    return Err(AgentPackageError::Config(format!(
                        "{entry_name}: timed out after {}ms",
                        timeout.as_millis()
                    )));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_handle.join();
                let _ = stderr_handle.join();
                return Err(AgentPackageError::Config(format!(
                    "{entry_name}: waiting for command: {e}"
                )));
            }
        }
    };

    let raw_out = Zeroizing::new(stdout_handle.join().unwrap_or_default());
    let _stderr = stderr_handle.join().unwrap_or_default();

    if !status.success() {
        return Err(AgentPackageError::Config(format!(
            "{entry_name}: exited with status {}",
            status
                .code()
                .map_or_else(|| "signal".to_string(), |c| c.to_string())
        )));
    }

    let text = Zeroizing::new(String::from_utf8(raw_out.to_vec()).map_err(|_| {
        AgentPackageError::Config(format!("{entry_name}: stdout is not valid UTF-8"))
    })?);
    let trimmed = text.trim_end_matches(&['\r', '\n'][..]);
    if trimmed.trim().is_empty() {
        return Err(AgentPackageError::Config(format!(
            "{entry_name}: produced empty credential value"
        )));
    }
    Ok(Zeroizing::new(trimmed.to_string()))
}
