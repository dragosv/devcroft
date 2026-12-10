//! Validated embedded and user-defined agent package recipes, bounded HTTPS
//! fetching, safe archive extraction, binary ABI/header verification, and
//! content-addressed immutable storage with explicit install pins (`add-agent-packages`
//! task group 2).

pub mod abi;
pub mod catalog;
pub mod embedded;
pub mod extract;
pub mod fetch;
pub mod recipe;
pub mod store;
#[cfg(test)]
mod tests;

use std::fmt;

pub use abi::{HostPlatform, check_host_compatibility, verify_object_headers};
pub use catalog::{Catalog, user_recipes_dir};
pub use extract::{ExtractLimits, extract_artifact};
pub use fetch::{FetchLimits, download_verified};
pub use recipe::{
    ArchiveFormat, ArtifactDecl, AuthBrokerDecl, AuthModeDecl, AuthStateDecl, CpuArch,
    EntrypointsDecl, Layout, LinuxLibc, LoadedRecipe, OsVersion, RecipeSource, RequiresDecl,
    ResolvedRecipe, parse_recipe,
};
pub use store::{
    AgentStore, InstalledPin, MaterializedAgent, install, list_store_state, materialize,
    pinned_object_ids, uninstall,
};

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
