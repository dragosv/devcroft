//! Symlink-safe host-side merges into sandbox `HOME` configuration files using
//! [`crate::runtime::owned_dir::OwnedDir`] (`O_NOFOLLOW` directory descriptors,
//! `O_EXCL` temp files, and `renameat`) (`add-agent-packages` Task 3.3).

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{Map, Value};

use super::AgentPackageError;
use super::recipe::is_safe_rel_path;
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

    for (k, v) in managed_entries {
        obj.insert(k.clone(), v.clone());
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
