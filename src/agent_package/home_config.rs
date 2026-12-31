//! Symlink-safe host-side merges into sandbox `HOME` configuration files using
//! [`crate::runtime::owned_dir::OwnedDir`] (`O_NOFOLLOW` directory descriptors,
//! `O_EXCL` temp files, and `renameat`) (`add-agent-packages` Task 3.3).

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{Map, Value};

use super::AgentPackageError;
use super::recipe::{ENDPOINT_PLACEHOLDER, ResolvedRecipe, is_safe_rel_path};
use crate::runtime::owned_dir::OwnedDir;

/// Merges `managed_entries` into the JSON object at `<artifact_dir>/home/<rel_path>`,
/// preserving all unrelated keys and existing permissions. Refuses any symlinked
/// directory/file, non-regular target, or malformed/non-object JSON at layer `config`
/// without replacing or altering the target.
pub fn merge_json_in_sandbox_home(
    artifact_dir: &Path,
    rel_path: &str,
    managed_entries: &BTreeMap<String, Value>,
) -> Result<(), AgentPackageError> {
    update_json_in_sandbox_home(artifact_dir, rel_path, |obj| {
        for (k, v) in managed_entries {
            obj.insert(k.clone(), v.clone());
        }
        Ok(true)
    })
}

/// Writes a selected recipe's settings into its sandbox `HOME`
/// (`add-claude-agent-recipe` 1.4): each `[launch.home_json]` entry where its
/// key is absent; when the mode's broker declares `approve_placeholder`,
/// that array replaced by the trailing characters of `placeholder`; and each
/// of its `endpoint_json` values replaced by its template with `endpoint`
/// filled in. `placeholder` and `endpoint` are the values this `up` gave the
/// sandbox. Every other key survives.
///
/// Returns one message per file left unchanged (a redirected, non-regular or
/// malformed file, or a value on the way that isn't an object), with what the
/// agent falls back to: it still starts, so the caller warns instead of
/// failing `up`. Without its endpoint the agent calls its vendor directly,
/// which the proxy refuses for a brokered host. Nothing is written through a
/// link.
pub fn apply_recipe_home_settings(
    artifact_dir: &Path,
    recipe: &ResolvedRecipe,
    placeholder: Option<&str>,
    endpoint: Option<&str>,
) -> Vec<String> {
    let mut by_file: BTreeMap<&str, Vec<(&str, Value, bool)>> = BTreeMap::new();
    for (spec, value) in &recipe.home_json {
        if let Some((rel, pointer)) = spec.split_once('#') {
            by_file
                .entry(rel)
                .or_default()
                .push((pointer, value.clone(), false));
        }
    }
    if let (Some(approval), Some(placeholder)) = (
        recipe
            .auth
            .broker
            .as_ref()
            .and_then(|b| b.approve_placeholder.as_ref()),
        placeholder,
    ) && let Some((rel, pointer)) = approval.json_key.split_once('#')
    {
        let n = approval.chars as usize;
        let tail: String = {
            let chars: Vec<char> = placeholder.chars().collect();
            chars[chars.len().saturating_sub(n)..].iter().collect()
        };
        by_file.entry(rel).or_default().push((
            pointer,
            Value::Array(vec![Value::String(tail)]),
            true,
        ));
    }

    let mut endpoint_files: Vec<&str> = Vec::new();
    if let (Some(broker), Some(endpoint)) = (recipe.auth.broker.as_ref(), endpoint) {
        for (spec, template) in &broker.endpoint_json {
            if let Some((rel, pointer)) = spec.split_once('#') {
                let value = template.replace(ENDPOINT_PLACEHOLDER, endpoint);
                by_file
                    .entry(rel)
                    .or_default()
                    .push((pointer, Value::String(value), true));
                endpoint_files.push(rel);
            }
        }
    }

    let mut left_unchanged = Vec::new();
    for (rel, entries) in by_file {
        let result = update_json_in_sandbox_home(artifact_dir, rel, |obj| {
            let mut changed = false;
            for (pointer, value, replace) in &entries {
                changed |= set_at_pointer(obj, pointer, value, *replace)?;
            }
            Ok(changed)
        });
        if let Err(e) = result {
            let fallback = if endpoint_files.contains(&rel) {
                "the agent starts without its broker endpoint, and the proxy refuses its direct \
                 model requests; fix or remove the file, then run `devcroft down` and `devcroft up`"
            } else {
                "the agent starts and may ask its first-run questions itself"
            };
            left_unchanged.push(format!(
                "`{rel}` in the sandbox HOME unchanged: {e} (fallback: {fallback})"
            ));
        }
    }
    left_unchanged
}

/// Sets `value` at `pointer` (plain segments, as recipe validation requires)
/// inside `obj`, creating missing objects on the way. Without `replace`, an
/// existing value is kept. Returns whether anything changed.
fn set_at_pointer(
    obj: &mut Map<String, Value>,
    pointer: &str,
    value: &Value,
    replace: bool,
) -> Result<bool, String> {
    let segments: Vec<&str> = pointer.trim_start_matches('/').split('/').collect();
    let Some((last, parents)) = segments.split_last() else {
        return Ok(false);
    };
    let mut cur = obj;
    for seg in parents {
        cur = match cur
            .entry((*seg).to_owned())
            .or_insert_with(|| Value::Object(Map::new()))
        {
            Value::Object(map) => map,
            _ => {
                return Err(format!(
                    "`{seg}` on the way to `{pointer}` is not an object"
                ));
            }
        };
    }
    match cur.get(*last) {
        Some(existing) if !replace || existing == value => Ok(false),
        _ => {
            cur.insert((*last).to_owned(), value.clone());
            Ok(true)
        }
    }
}

/// Reads the JSON object at `<artifact_dir>/home/<rel_path>` (an empty one
/// when the file is absent), lets `update` change it, and writes it back
/// atomically when `update` reports a change. Refuses a symlinked directory
/// or file, a non-regular target and malformed or non-object JSON at layer
/// `config`, without altering the target.
fn update_json_in_sandbox_home(
    artifact_dir: &Path,
    rel_path: &str,
    update: impl FnOnce(&mut Map<String, Value>) -> Result<bool, String>,
) -> Result<(), AgentPackageError> {
    if !is_safe_rel_path(rel_path) {
        return Err(AgentPackageError::Config(format!(
            "sandbox HOME config path `{rel_path}` must be a safe relative path"
        )));
    }
    let home_dir = OwnedDir::open(artifact_dir, "home").map_err(|e| {
        AgentPackageError::Config(format!(
            "opening sandbox HOME under {}: {e}",
            artifact_dir.display()
        ))
    })?;

    let rel = Path::new(rel_path);
    let file_name = rel
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| AgentPackageError::Config(format!("invalid filename in `{rel_path}`")))?;
    let parent_dir = match rel.parent() {
        Some(p) if !p.as_os_str().is_empty() => home_dir.open_subpath(p, true).map_err(|e| {
            AgentPackageError::Config(format!(
                "sandbox HOME directory `{}` for `{rel_path}`: {e}",
                p.display()
            ))
        })?,
        _ => home_dir,
    };

    let (mut obj, mode) = match parent_dir
        .read_regular_file(file_name)
        .map_err(|e| AgentPackageError::Config(format!("reading sandbox HOME `{rel_path}`: {e}")))?
    {
        None => (Map::new(), 0o600),
        Some((bytes, mode)) => {
            let val: Value = serde_json::from_slice(&bytes).map_err(|e| {
                AgentPackageError::Config(format!(
                    "sandbox HOME `{rel_path}` contains malformed JSON: {e}"
                ))
            })?;
            let Value::Object(map) = val else {
                return Err(AgentPackageError::Config(format!(
                    "sandbox HOME `{rel_path}` must contain a JSON object"
                )));
            };
            (map, if mode == 0 { 0o600 } else { mode })
        }
    };

    if !update(&mut obj)
        .map_err(|e| AgentPackageError::Config(format!("sandbox HOME `{rel_path}`: {e}")))?
    {
        return Ok(());
    }

    let mut out = serde_json::to_vec_pretty(&Value::Object(obj))
        .map_err(|e| AgentPackageError::Config(format!("serializing `{rel_path}`: {e}")))?;
    out.push(b'\n');

    parent_dir
        .write_atomic_regular(file_name, &out, mode)
        .map_err(|e| {
            AgentPackageError::Config(format!("writing sandbox HOME `{rel_path}` atomically: {e}"))
        })?;
    Ok(())
}
