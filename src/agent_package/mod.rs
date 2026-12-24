//! Validated embedded and user-defined agent package recipes, bounded HTTPS
//! fetching, safe archive extraction, binary ABI/header verification, and
//! content-addressed immutable storage with explicit install pins (`add-agent-packages`
//! task group 2).

pub mod abi;
pub mod acp;
pub mod auth_state;
pub mod catalog;
pub mod credential_cmd;
pub mod embedded;
pub mod extract;
pub mod fetch;
pub mod home_config;
pub mod recipe;
pub mod run;
pub mod selection;
pub mod store;
pub mod target;
#[cfg(test)]
mod tests;

use std::fmt;

pub use abi::{
    HostPlatform, check_host_compatibility, verify_agent_executable_grants, verify_object_headers,
};
pub use acp::{
    ACP_EDITORS, ACP_EOF_GRACE, AcpAttach, check_acp_recipe, plan_agent_acp, resolve_acp_argv,
    zed_config,
};
pub use auth_state::{FoundAuthState, enforce_or_drop_auth_state, inspect_auth_state};
pub use catalog::{Catalog, user_recipes_dir};
pub use credential_cmd::{
    CredentialCmdOptions, CredentialStatus, DEFAULT_CREDENTIAL_CMD_TIMEOUT,
    inspect_credential_status, resolve_api_key_for_up,
};
pub use extract::{ExtractLimits, extract_artifact, extract_npm_package};
pub use fetch::{ExpectedDigest, FetchLimits, download_digest, download_verified};
pub use home_config::{apply_recipe_home_settings, merge_json_in_sandbox_home};
pub use recipe::{
    ArchiveFormat, ArtifactDecl, AuthBrokerDecl, AuthModeDecl, AuthStateDecl, CpuArch,
    EntrypointsDecl, Layout, LinuxLibc, LoadedRecipe, NpmLockDecl, NpmPackageDecl, OsVersion,
    RecipeSource, RequiresDecl, ResolvedRecipe, parse_recipe,
};
pub use run::{
    AgentRunAction, agent_run_extra_args, broker_endpoint_args, build_agent_launch_env,
    check_qualified_object, ensure_recorded_materialized, plan_agent_run, resolve_interactive_argv,
};
pub use selection::{
    AGENT_PROTOCOL_VERSION, AgentCliFlags, AgentStaleness, AuthModeTransition, RemedyTarget,
    SelectionContext, SelectionOutcome, UpgradeDiff, check_agent_staleness,
    format_retained_state_line, format_up_remedy, resolve_selection, retained_mode1_state_paths,
    select_auth_mode, update_mode1_recipes,
};
pub use store::{
    AgentStore, InstalledPin, MaterializedAgent, install, list_store_state, materialize,
    pinned_object_ids, uninstall,
};
pub use target::{ResolvedTarget, TargetResolveRequest, find_intervening_git_root, resolve_target};

/// Errors produced while validating recipes, resolving host compatibility,
/// fetching/extracting artifacts, or managing the agent store.
///
/// Every variant maps deterministically to devcroft's layered error contract:
/// `Config` -> `config:` (exit 2), `Provider` -> `provider:` (exit 3),
/// `Backend` -> `backend:` (exit 4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentPackageError {
    /// Invalid recipe, missing selection/platform/version, incompatible host OS/libc/arch.
    Config(String),
    /// Download, checksum, archive extraction, header/ABI verification, or store failure.
    Provider(String),
    /// Platform sandbox prerequisite refusal at backend boundary.
    Backend(String),
}

impl AgentPackageError {
    /// Returns the error contract layer name (`config`, `provider`, or `backend`).
    pub fn layer(&self) -> &'static str {
        match self {
            Self::Config(_) => "config",
            Self::Provider(_) => "provider",
            Self::Backend(_) => "backend",
        }
    }

    /// Returns devcroft's stable CLI exit code for this error layer.
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Config(_) => 2,
            Self::Provider(_) => 3,
            Self::Backend(_) => 4,
        }
    }
}

impl fmt::Display for AgentPackageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(msg) => write!(f, "config: {msg}"),
            Self::Provider(msg) => write!(f, "provider: {msg}"),
            Self::Backend(msg) => write!(f, "backend: {msg}"),
        }
    }
}

impl std::error::Error for AgentPackageError {}
