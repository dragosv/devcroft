//! Shared target sandbox resolution for `agent run`, `agent acp`, `status`,
//! and copyable remedies (`add-agent-packages` Task 3.1).

use std::path::{Path, PathBuf};

use crate::config::{MANIFEST_FILE_NAME, Manifest};
use crate::lifecycle::{Meta, list_recorded_sandboxes, list_recorded_sandboxes_in};

use super::AgentPackageError;
use super::selection::RemedyTarget;

/// Inputs to [`resolve_target`].
#[derive(Debug, Clone, Copy)]
pub struct TargetResolveRequest<'a> {
    /// Explicit `--sandbox <name>` (or positional `[name]` in `status`).
    pub sandbox: Option<&'a str>,
    /// Caller's working directory.
    pub cwd: &'a Path,
    /// Optional state directory override (defaults to devcroft's data dir).
    pub state_root: Option<&'a Path>,
}

/// Target sandbox resolved by [`resolve_target`].
#[derive(Debug, Clone)]
pub struct ResolvedTarget {
    /// Effective sandbox name (`Meta` / `--name` override, or `manifest.sandbox.name`).
    pub sandbox_name: String,
    /// Sandbox name as written inside `<project_root>/devcroft.toml`.
    pub manifest_sandbox_name: String,
    /// Project root containing `devcroft.toml`.
    pub project_root: PathBuf,
    /// Parsed manifest with `manifest.sandbox.name == sandbox_name`.
    pub manifest: Manifest,
    /// Recorded `Meta`, if this sandbox has state on disk.
    pub meta: Option<Meta>,
}

impl ResolvedTarget {
    /// Builds a [`RemedyTarget`] for formatting copyable `up` commands.
    pub fn remedy_target<'a>(&'a self, cwd: &'a Path) -> RemedyTarget<'a> {
        RemedyTarget {
            cwd,
            project_root: &self.project_root,
            sandbox_name: &self.sandbox_name,
            manifest_sandbox_name: &self.manifest_sandbox_name,
        }
    }
}

/// Checks whether any directory strictly below `chosen_root` on the path to
/// `canon_cwd` (inclusive of `canon_cwd`) contains a `.git` entry (directory or
/// file, matched by name only), returning the deepest such Git repository root.
pub fn find_intervening_git_root(canon_cwd: &Path, chosen_root: &Path) -> Option<PathBuf> {
    let canon_chosen = canon_path(chosen_root);
    let mut cur = canon_path(canon_cwd);
    loop {
        if cur == canon_chosen || !cur.starts_with(&canon_chosen) {
            return None;
        }
        if std::fs::symlink_metadata(cur.join(".git")).is_ok() {
            return Some(cur);
        }
        if !cur.pop() {
            return None;
        }
    }
}

/// Resolves the target sandbox for `agent run`, `agent acp`, and `status`.
pub fn resolve_target(req: &TargetResolveRequest<'_>) -> Result<ResolvedTarget, AgentPackageError> {
    let recorded = match req.state_root {
        Some(root) => list_recorded_sandboxes_in(root),
        None => list_recorded_sandboxes(),
    }
    .map_err(|e| AgentPackageError::Config(format!("reading sandbox state: {e}")))?;

    let canon_cwd = canon_path(req.cwd);

    if let Some(explicit) = req.sandbox {
        if !crate::config::is_valid_name(explicit) {
            return Err(AgentPackageError::Config(format!(
                "'{explicit}' is not a valid sandbox name ([a-z0-9][a-z0-9-]{{0,31}}); did you mean '{}'?",
                crate::config::slugify(explicit)
            )));
        }
        if let Some((name, meta)) = recorded.into_iter().find(|(n, _)| n == explicit) {
            let project_root = PathBuf::from(&meta.project_root);
            let parsed = load_manifest_at(&project_root)?;
            let manifest_sandbox_name = parsed.sandbox.name.clone();
            let manifest = with_sandbox_name(parsed, &name);
            return Ok(ResolvedTarget {
                sandbox_name: name,
                manifest_sandbox_name,
                project_root,
                manifest,
                meta: Some(meta),
            });
        }
        if let Some((manifest_root, parsed)) = discover_nearest_manifest_for_explicit(&canon_cwd)? {
            if parsed.sandbox.name == explicit {
                return Ok(ResolvedTarget {
                    sandbox_name: explicit.to_string(),
                    manifest_sandbox_name: parsed.sandbox.name.clone(),
                    project_root: manifest_root,
                    manifest: parsed,
                    meta: None,
                });
            }
            return Err(AgentPackageError::Config(format!(
                "the manifest discovered from `{}` is for sandbox `{}`, not `{explicit}` (pass `--sandbox {}` or run from `{explicit}`'s project directory)",
                manifest_root.display(),
                parsed.sandbox.name,
                parsed.sandbox.name
            )));
        }
        return Err(AgentPackageError::Config(format!(
            "sandbox `{explicit}` was not found (no recorded state and no `{MANIFEST_FILE_NAME}` matching it from `{}`)",
            canon_cwd.display()
        )));
    }

    let manifest_candidate = discover_nearest_manifest_past_git(&canon_cwd)?;

    // Collect recorded sandboxes whose project_root is an ancestor of (or equals) cwd.
    let mut matching_recorded: Vec<(usize, PathBuf, String, Meta)> = recorded
        .into_iter()
        .filter_map(|(name, meta)| {
            let rec_root = canon_path(Path::new(&meta.project_root));
            if canon_cwd.starts_with(&rec_root) {
                let depth = rec_root.components().count();
                Some((depth, rec_root, name, meta))
            } else {
                None
            }
        })
        .collect();

    let deepest_rec_depth = matching_recorded.iter().map(|(d, _, _, _)| *d).max();
    let manifest_depth = manifest_candidate
        .as_ref()
        .map(|(root, _)| canon_path(root).components().count());

    match (manifest_candidate, deepest_rec_depth) {
        (None, None) => Err(AgentPackageError::Config(format!(
            "no `{MANIFEST_FILE_NAME}` or recorded sandbox found for `{}`; run inside a project or pass `--sandbox <name>`",
            canon_cwd.display()
        ))),
        (Some((m_root, parsed)), None) => {
            if let Some(git_root) = find_intervening_git_root(&canon_cwd, &m_root) {
                return Err(AgentPackageError::Config(format!(
                    "`{}` is a nested Git repository inside `{}` without its own `{MANIFEST_FILE_NAME}`; pass `--sandbox {}` to target the outer project explicitly",
                    git_root.display(),
                    m_root.display(),
                    parsed.sandbox.name
                )));
            }
            Ok(ResolvedTarget {
                sandbox_name: parsed.sandbox.name.clone(),
                manifest_sandbox_name: parsed.sandbox.name.clone(),
                project_root: m_root,
                manifest: parsed,
                meta: None,
            })
        }
        (Some((m_root, parsed)), Some(rec_depth))
            if manifest_depth.is_some_and(|md| md > rec_depth) =>
        {
            if let Some(git_root) = find_intervening_git_root(&canon_cwd, &m_root) {
                return Err(AgentPackageError::Config(format!(
                    "`{}` is a nested Git repository inside `{}` without its own `{MANIFEST_FILE_NAME}`; pass `--sandbox {}` to target the outer project explicitly",
                    git_root.display(),
                    m_root.display(),
                    parsed.sandbox.name
                )));
            }
            Ok(ResolvedTarget {
                sandbox_name: parsed.sandbox.name.clone(),
                manifest_sandbox_name: parsed.sandbox.name.clone(),
                project_root: m_root,
                manifest: parsed,
                meta: None,
            })
        }
        (_, Some(rec_depth)) => {
            matching_recorded.retain(|(d, _, _, _)| *d == rec_depth);
            let chosen_root = matching_recorded[0].1.clone();
            let candidates: Vec<(String, Meta)> = matching_recorded
                .into_iter()
                .map(|(_, _, n, m)| (n, m))
                .collect();

            if let Some(git_root) = find_intervening_git_root(&canon_cwd, &chosen_root) {
                let hint = if candidates.len() == 1 {
                    format!("--sandbox {}", candidates[0].0)
                } else {
                    let names: Vec<&str> = candidates.iter().map(|(n, _)| n.as_str()).collect();
                    format!("--sandbox <{}>", names.join("|"))
                };
                return Err(AgentPackageError::Config(format!(
                    "`{}` is a nested Git repository inside `{}` without its own `{MANIFEST_FILE_NAME}`; pass `{hint}` to target the outer project explicitly",
                    git_root.display(),
                    chosen_root.display(),
                )));
            }

            if candidates.len() > 1 {
                let names: Vec<&str> = candidates.iter().map(|(n, _)| n.as_str()).collect();
                return Err(AgentPackageError::Config(format!(
                    "multiple recorded sandboxes share `{}` ({}); pass `--sandbox <name>` (e.g. `--sandbox {}`)",
                    chosen_root.display(),
                    names.join(", "),
                    names[0]
                )));
            }

            let (name, meta) = candidates.into_iter().next().expect("non-empty candidates");
            let orig_root = PathBuf::from(&meta.project_root);
            let parsed = load_manifest_at(&orig_root)?;
            let manifest_sandbox_name = parsed.sandbox.name.clone();
            let manifest = with_sandbox_name(parsed, &name);
            Ok(ResolvedTarget {
                sandbox_name: name,
                manifest_sandbox_name,
                project_root: orig_root,
                manifest,
                meta: Some(meta),
            })
        }
    }
}

fn canon_path(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

fn with_sandbox_name(parsed: Manifest, name: &str) -> Manifest {
    Manifest {
        sandbox: crate::config::Sandbox {
            name: name.to_string(),
        },
        ..parsed
    }
}

fn load_manifest_at(project_root: &Path) -> Result<Manifest, AgentPackageError> {
    let manifest_path = project_root.join(MANIFEST_FILE_NAME);
    let text = std::fs::read_to_string(&manifest_path).map_err(|e| {
        AgentPackageError::Config(format!("reading {}: {e}", manifest_path.display()))
    })?;
    let (manifest, _warnings) = crate::config::parse(&text).map_err(|e| {
        AgentPackageError::Config(format!("parsing {}: {e}", manifest_path.display()))
    })?;
    Ok(manifest)
}

fn discover_nearest_manifest_for_explicit(
    start: &Path,
) -> Result<Option<(PathBuf, Manifest)>, AgentPackageError> {
    let Ok(manifest_path) = crate::config::discover(start) else {
        return Ok(None);
    };
    let root = manifest_path
        .parent()
        .unwrap_or(Path::new("/"))
        .to_path_buf();
    let parsed = load_manifest_at(&root)?;
    Ok(Some((root, parsed)))
}

fn discover_nearest_manifest_past_git(
    start: &Path,
) -> Result<Option<(PathBuf, Manifest)>, AgentPackageError> {
    let mut dir = canon_path(start);
    loop {
        let candidate = dir.join(MANIFEST_FILE_NAME);
        if candidate.is_file() {
            let parsed = load_manifest_at(&dir)?;
            return Ok(Some((dir, parsed)));
        }
        if !dir.pop() {
            return Ok(None);
        }
    }
}
