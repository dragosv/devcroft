//! Untrusted-checkout Git state protection (`add-manifest-approval` D11).
//!
//! Protects what Git executes on the host during routine commands without
//! user review:
//! - `.git/config` and `.git/hooks/` (created empty if absent — the sole
//!   host-checkout directory creation permitted by D11);
//! - `.git/config.worktree` when `extensions.worktreeConfig` is enabled (an
//!   absent file is refused at layer `config` rather than created);
//! - a linked worktree's `.git` pointer file;
//! - every existing path inside the workspace named by the repository's Git
//!   configuration as a hooks directory (`core.hooksPath`) or command
//!   (`core.fsmonitor`, `core.sshCommand`, `core.pager`, `filter.*.clean`,
//!   `filter.*.smudge`, `filter.*.process`).
//!
//! Objects, refs, and the index remain writable so commits still work.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Whether a protected path is a single file or a directory subtree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ProtectedKind {
    File,
    Dir,
}

/// A path protected from modification inside an untrusted sandbox.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ProtectedPath {
    pub path: PathBuf,
    pub kind: ProtectedKind,
}

/// Always-protected manifest & checkout-identity files (`add-manifest-approval` D9).
pub fn manifest_protected_paths(canonical_root: &Path) -> Vec<PathBuf> {
    vec![
        canonical_root.join(crate::config::MANIFEST_FILE_NAME),
        canonical_root.join(super::CHECKOUT_ID_REL),
    ]
}

/// Discover read-only Git protection targets for an untrusted checkout.
///
/// Pure Rust parsing: never executes `git` against an untrusted repository.
pub fn collect_untrusted_git_protections(
    canonical_root: &Path,
) -> Result<Vec<ProtectedPath>, String> {
    git_protections(canonical_root, true)
}

/// What [`collect_untrusted_git_protections`] protects, without creating a
/// missing `.git/hooks/`, for commands that only describe the policy.
pub fn preview_untrusted_git_protections(
    canonical_root: &Path,
) -> Result<Vec<ProtectedPath>, String> {
    git_protections(canonical_root, false)
}

fn git_protections(
    canonical_root: &Path,
    create_hooks: bool,
) -> Result<Vec<ProtectedPath>, String> {
    let git_entry = canonical_root.join(".git");
    let meta = match std::fs::symlink_metadata(&git_entry) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("inspecting {}: {e}", git_entry.display())),
    };

    let mut out = Vec::new();
    let mut push = |path: PathBuf, kind: ProtectedKind| {
        let entry = ProtectedPath { path, kind };
        if !out.contains(&entry) {
            out.push(entry);
        }
    };

    if meta.file_type().is_symlink() {
        return Err(format!(
            "{} is a symlink; refusing untrusted checkout with symlinked .git",
            git_entry.display()
        ));
    }

    if meta.is_file() {
        // Linked worktree pointer file: protect `.git` itself.
        push(git_entry.clone(), ProtectedKind::File);
        // If `gitdir:` points inside this checkout, also inspect it.
        if let Ok(text) = std::fs::read_to_string(&git_entry)
            && let Some(raw) = text
                .lines()
                .find_map(|l| l.trim().strip_prefix("gitdir:"))
                .map(str::trim)
        {
            let target = {
                let p = PathBuf::from(raw);
                if p.is_absolute() {
                    p
                } else {
                    canonical_root.join(p)
                }
            };
            if let Ok(canon_target) = target.canonicalize()
                && canon_target.starts_with(canonical_root)
                && canon_target.is_dir()
            {
                collect_git_dir_protections(
                    canonical_root,
                    &canon_target,
                    create_hooks,
                    &mut push,
                )?;
            }
        }
        return Ok(out);
    }

    if meta.is_dir() {
        collect_git_dir_protections(canonical_root, &git_entry, create_hooks, &mut push)?;
    }

    Ok(out)
}

fn collect_git_dir_protections(
    canonical_root: &Path,
    git_dir: &Path,
    create_hooks: bool,
    push: &mut impl FnMut(PathBuf, ProtectedKind),
) -> Result<(), String> {
    // `.git/hooks/` — create empty if missing (the sole host-checkout creation allowed by D11).
    let hooks_dir = git_dir.join("hooks");
    match std::fs::symlink_metadata(&hooks_dir) {
        Ok(m) if m.is_dir() => push(hooks_dir, ProtectedKind::Dir),
        Ok(m) if m.file_type().is_symlink() => {
            return Err(format!(
                "{} is a symlink; refusing untrusted checkout with symlinked .git/hooks",
                hooks_dir.display()
            ));
        }
        Ok(_) => push(hooks_dir, ProtectedKind::File),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if create_hooks {
                std::fs::create_dir(&hooks_dir)
                    .map_err(|e| format!("creating empty {}: {e}", hooks_dir.display()))?;
            }
            push(hooks_dir, ProtectedKind::Dir);
        }
        Err(e) => return Err(format!("inspecting {}: {e}", hooks_dir.display())),
    }

    let config_path = git_dir.join("config");
    let mut cfg = BTreeMap::new();
    match std::fs::symlink_metadata(&config_path) {
        Ok(m) if m.is_file() => {
            push(config_path.clone(), ProtectedKind::File);
            let text = std::fs::read_to_string(&config_path)
                .map_err(|e| format!("reading {}: {e}", config_path.display()))?;
            cfg = parse_git_config(&text);
        }
        Ok(m) if m.file_type().is_symlink() => {
            return Err(format!(
                "{} is a symlink; refusing untrusted checkout with symlinked .git/config",
                config_path.display()
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("inspecting {}: {e}", config_path.display())),
    }

    // `extensions.worktreeConfig = true` requires `.git/config.worktree` to exist
    // so we can protect it; never create it ourselves.
    let worktree_cfg_enabled = cfg
        .get("extensions")
        .and_then(|s| s.get("worktreeconfig"))
        .is_some_and(|v| is_git_true(v));
    let worktree_cfg_path = git_dir.join("config.worktree");
    if worktree_cfg_enabled {
        match std::fs::symlink_metadata(&worktree_cfg_path) {
            Ok(m) if m.is_file() => {
                push(worktree_cfg_path.clone(), ProtectedKind::File);
                let text = std::fs::read_to_string(&worktree_cfg_path)
                    .map_err(|e| format!("reading {}: {e}", worktree_cfg_path.display()))?;
                let wt_cfg = parse_git_config(&text);
                for (sec, keys) in wt_cfg {
                    cfg.entry(sec).or_default().extend(keys);
                }
            }
            Ok(m) if m.file_type().is_symlink() => {
                return Err(format!(
                    "{} is a symlink; refusing untrusted checkout",
                    worktree_cfg_path.display()
                ));
            }
            Ok(_) => {
                return Err(format!(
                    "{} is not a regular file; refusing untrusted checkout",
                    worktree_cfg_path.display()
                ));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(format!(
                    "extensions.worktreeConfig is enabled in {} but {} is absent; \
                     create it or run `devcroft trust`",
                    config_path.display(),
                    worktree_cfg_path.display()
                ));
            }
            Err(e) => return Err(format!("inspecting {}: {e}", worktree_cfg_path.display())),
        }
    } else if worktree_cfg_path.exists() {
        // Still protect if present even without the extension flag.
        if std::fs::symlink_metadata(&worktree_cfg_path).is_ok_and(|m| m.is_file()) {
            push(worktree_cfg_path, ProtectedKind::File);
        }
    }

    // Protect workspace paths named by `core.hooksPath`, `core.fsmonitor`,
    // `core.sshCommand`, `core.pager`, and `filter.*.{clean,smudge,process}`.
    if let Some(core) = cfg.get("core") {
        if let Some(hooks_path) = core.get("hookspath") {
            protect_workspace_target(canonical_root, hooks_path, true, push);
        }
        for cmd_key in ["fsmonitor", "sshcommand", "pager"] {
            if let Some(val) = core.get(cmd_key)
                && let Some(token) = first_command_token(val)
            {
                protect_workspace_target(canonical_root, &token, false, push);
            }
        }
    }
    for (section, keys) in &cfg {
        if section.starts_with("filter.") {
            for k in ["clean", "smudge", "process"] {
                if let Some(val) = keys.get(k)
                    && let Some(token) = first_command_token(val)
                {
                    protect_workspace_target(canonical_root, &token, false, push);
                }
            }
        }
    }

    Ok(())
}

fn protect_workspace_target(
    canonical_root: &Path,
    raw: &str,
    allow_bare_name: bool,
    push: &mut impl FnMut(PathBuf, ProtectedKind),
) {
    let trimmed = raw.trim().trim_matches('"').trim_matches('\'');
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("false")
        || trimmed.eq_ignore_ascii_case("true")
    {
        return;
    }
    if !allow_bare_name && !trimmed.contains('/') && !trimmed.starts_with('.') {
        return;
    }
    let candidate = {
        let p = PathBuf::from(trimmed);
        if p.is_absolute() {
            p
        } else {
            canonical_root.join(p)
        }
    };
    let Ok(canon) = candidate.canonicalize() else {
        return;
    };
    if !canon.starts_with(canonical_root) || canon == canonical_root {
        return;
    }
    let kind = if canon.is_dir() {
        ProtectedKind::Dir
    } else {
        ProtectedKind::File
    };
    push(canon, kind);
}

fn is_git_true(v: &str) -> bool {
    matches!(
        v.trim().to_ascii_lowercase().as_str(),
        "true" | "yes" | "on" | "1"
    )
}

fn first_command_token(cmd: &str) -> Option<String> {
    let s = cmd.trim();
    if s.is_empty() {
        return None;
    }
    if let Some(rest) = s.strip_prefix('"') {
        let end = rest.find('"')?;
        return Some(rest[..end].to_string());
    }
    if let Some(rest) = s.strip_prefix('\'') {
        let end = rest.find('\'')?;
        return Some(rest[..end].to_string());
    }
    s.split_whitespace().next().map(str::to_string)
}

/// Minimal pure-Rust `.git/config` INI parser (sections and lowercase keys).
pub(crate) fn parse_git_config(text: &str) -> BTreeMap<String, BTreeMap<String, String>> {
    let mut map: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut section = String::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix('[')
            && let Some(end) = rest.find(']')
        {
            let header = rest[..end].trim();
            if let Some((sec, sub)) = header.split_once(char::is_whitespace) {
                let sub_clean = sub.trim().trim_matches('"');
                section = format!("{}.{}", sec.to_ascii_lowercase(), sub_clean);
            } else {
                section = header.to_ascii_lowercase();
            }
            continue;
        }
        if section.is_empty() {
            continue;
        }
        if let Some((key, val)) = trimmed.split_once('=') {
            let k = key.trim().to_ascii_lowercase();
            let v = strip_inline_comment(val).trim().to_string();
            map.entry(section.clone()).or_default().insert(k, v);
        } else {
            // Bare key in git config means boolean true.
            let k = trimmed.to_ascii_lowercase();
            map.entry(section.clone())
                .or_default()
                .insert(k, "true".to_string());
        }
    }
    map
}

fn strip_inline_comment(val: &str) -> &str {
    let mut in_quote: Option<char> = None;
    let mut escaped = false;
    for (idx, ch) in val.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && in_quote != Some('\'') {
            escaped = true;
            continue;
        }
        match in_quote {
            Some(q) if ch == q => in_quote = None,
            Some(_) => {}
            None if ch == '"' || ch == '\'' => in_quote = Some(ch),
            None if ch == '#' || ch == ';' => return &val[..idx],
            None => {}
        }
    }
    val
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_git_config_sections_and_protects_hooks_path_and_commands() {
        let dir = std::env::temp_dir()
            .join(format!(
                "devcroft-git-protect-{}-{}",
                std::process::id(),
                rand::random::<u64>()
            ))
            .canonicalize()
            .unwrap_or_else(|_| {
                let d = std::env::temp_dir().join(format!(
                    "devcroft-git-protect-{}-{}",
                    std::process::id(),
                    rand::random::<u64>()
                ));
                std::fs::create_dir_all(&d).unwrap();
                d.canonicalize().unwrap()
            });
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::create_dir_all(dir.join(".husky")).unwrap();
        std::fs::create_dir_all(dir.join("scripts")).unwrap();
        std::fs::write(dir.join("scripts/fsmon.sh"), "#!/bin/sh\n").unwrap();
        std::fs::write(
            dir.join(".git/config"),
            "[core]\n\thooksPath = .husky\n\tfsmonitor = ./scripts/fsmon.sh\n",
        )
        .unwrap();

        let protected = collect_untrusted_git_protections(&dir).unwrap();
        assert!(dir.join(".git/hooks").is_dir(), "empty .git/hooks created");
        assert!(protected.contains(&ProtectedPath {
            path: dir.join(".git/hooks"),
            kind: ProtectedKind::Dir,
        }));
        assert!(protected.contains(&ProtectedPath {
            path: dir.join(".git/config"),
            kind: ProtectedKind::File,
        }));
        assert!(protected.contains(&ProtectedPath {
            path: dir.join(".husky"),
            kind: ProtectedKind::Dir,
        }));
        assert!(protected.contains(&ProtectedPath {
            path: dir.join("scripts/fsmon.sh"),
            kind: ProtectedKind::File,
        }));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_worktree_config_when_extension_enabled_fails() {
        let d = std::env::temp_dir().join(format!(
            "devcroft-git-wtcfg-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(d.join(".git")).unwrap();
        let dir = d.canonicalize().unwrap();
        std::fs::write(
            dir.join(".git/config"),
            "[extensions]\n\tworktreeConfig = true\n",
        )
        .unwrap();
        let err = collect_untrusted_git_protections(&dir).unwrap_err();
        assert!(err.contains("config.worktree"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
