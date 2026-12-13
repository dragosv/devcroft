//! Embedded recipes compiled into devcroft (`agents/recipes/<name>/<version>.toml`).

use super::AgentPackageError;
use super::recipe::{LoadedRecipe, RecipeSource, parse_recipe};

const EMBEDDED_RECIPE_TEXTS: &[(&str, &str)] = &[
    (
        "claude-code/2.1.332.toml",
        include_str!("../../agents/recipes/claude-code/2.1.332.toml"),
    ),
    (
        "goose/1.62.0.toml",
        include_str!("../../agents/recipes/goose/1.62.0.toml"),
    ),
    (
        "opencode/2.5.1.toml",
        include_str!("../../agents/recipes/opencode/2.5.1.toml"),
    ),
];

/// Parses and returns every embedded recipe shipped in this release.
pub fn load_embedded_recipes() -> Result<Vec<LoadedRecipe>, AgentPackageError> {
    EMBEDDED_RECIPE_TEXTS
        .iter()
        .map(|(_, text)| parse_recipe(text, RecipeSource::Embedded))
        .collect()
}
