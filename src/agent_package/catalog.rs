//! Recipe discovery across embedded recipes and user recipes under `agents/`
//! beside the resolved user configuration file (honoring `XDG_CONFIG_HOME`).

use std::path::{Path, PathBuf};

use super::AgentPackageError;
use super::embedded::load_embedded_recipes;
use super::recipe::{LoadedRecipe, RecipeSource, parse_recipe};

/// Directory containing user-authored recipes (`$XDG_CONFIG_HOME/devcroft/agents`
/// or `~/.config/devcroft/agents`).
pub fn user_recipes_dir() -> Option<PathBuf> {
    crate::config::user_config_path().and_then(|p| p.parent().map(|dir| dir.join("agents")))
}

/// Combined catalog of embedded and user recipes.
#[derive(Debug, Clone)]
pub struct Catalog {
    pub recipes: Vec<LoadedRecipe>,
}

impl Catalog {
    /// Loads embedded recipes plus all user recipes in [`user_recipes_dir`].
    pub fn load() -> Result<Self, AgentPackageError> {
        Self::load_with_user_dir(user_recipes_dir().as_deref())
    }

    /// Loads embedded recipes plus any `.toml` recipes under `user_dir`.
    pub fn load_with_user_dir(user_dir: Option<&Path>) -> Result<Self, AgentPackageError> {
        let mut recipes = load_embedded_recipes()?;
        if let Some(dir) = user_dir
            && dir.exists()
        {
            let mut files = Vec::new();
            collect_toml_files(dir, &mut files).map_err(|e| {
                AgentPackageError::Config(format!("reading {}: {e}", dir.display()))
            })?;
            files.sort();
            for path in files {
                let text = std::fs::read_to_string(&path).map_err(|e| {
                    AgentPackageError::Config(format!("reading {}: {e}", path.display()))
                })?;
                let loaded = parse_recipe(&text, RecipeSource::User(path))?;
                recipes.push(loaded);
            }
        }
        Ok(Self { recipes })
    }

    /// All distinct recipe names available in the catalog.
    pub fn recipe_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.recipes.iter().map(|r| r.name.clone()).collect();
        names.sort();
        names.dedup();
        names
    }

    /// Looks up a recipe by name and optional version, preferring a user recipe
    /// when both embedded and user recipes define the same `(name, version)`.
    pub fn find(
        &self,
        name: &str,
        version: Option<&str>,
    ) -> Result<&LoadedRecipe, AgentPackageError> {
        let matching_name: Vec<&LoadedRecipe> =
            self.recipes.iter().filter(|r| r.name == name).collect();
        if matching_name.is_empty() {
            let available = self.recipe_names().join(", ");
            return Err(AgentPackageError::Config(format!(
                "unknown agent recipe `{name}` (available: {available})"
            )));
        }

        let candidates: Vec<&LoadedRecipe> = match version {
            Some(v) => {
                let by_ver: Vec<&LoadedRecipe> = matching_name
                    .iter()
                    .copied()
                    .filter(|r| r.version == v)
                    .collect();
                if by_ver.is_empty() {
                    let vers: Vec<&str> =
                        matching_name.iter().map(|r| r.version.as_str()).collect();
                    return Err(AgentPackageError::Config(format!(
                        "recipe `{name}` has no version `{v}` (available: {})",
                        vers.join(", ")
                    )));
                }
                by_ver
            }
            None => matching_name,
        };

        // Prefer user recipes over embedded ones when both match; otherwise
        // pick the highest version lexicographically / newest added.
        if let Some(user_recipe) = candidates
            .iter()
            .rfind(|r| matches!(r.source, RecipeSource::User(_)))
        {
            return Ok(user_recipe);
        }
        Ok(candidates
            .into_iter()
            .max_by(|a, b| a.version.cmp(&b.version))
            .expect("non-empty candidate list"))
    }
}

fn collect_toml_files(dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path)?;
        if meta.file_type().is_dir() {
            collect_toml_files(&path, out)?;
        } else if meta.file_type().is_file()
            && path.extension().and_then(|e| e.to_str()) == Some("toml")
        {
            out.push(path);
        }
    }
    Ok(())
}
