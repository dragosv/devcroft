//! `devcroft ssh-config` (ssh spec's "ssh-config emission" requirement,
//! task 6.2 + `add-ux-diagnostics-phase2` D1): the wildcard `Host *.devcroft`
//! block from design.md decision 3, a pure planner/differ (`--diff`), and an
//! atomic, marker-validated insert/update into `~/.ssh/config` for `--write`.

use std::fmt;
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

const BEGIN_MARKER: &str = "# >>> devcroft managed block — do not edit >>>";
const END_MARKER: &str = "# <<< devcroft managed block — do not edit <<<";

/// Errors returned when planning or updating `~/.ssh/config`.
#[derive(Debug)]
pub enum SshConfigError {
    /// Existing file could not be read (permissions, directory, invalid UTF-8);
    /// never silently treated as empty.
    Unreadable(String),
    /// Existing file has unmatched, inverted, or duplicated devcroft markers.
    Ambiguous(String),
    /// Filesystem write/rename failure.
    Io(io::Error),
}

impl SshConfigError {
    pub fn exit_code(&self) -> i32 {
        match self {
            SshConfigError::Ambiguous(_) => 2,
            SshConfigError::Unreadable(_) | SshConfigError::Io(_) => 1,
        }
    }
}

impl From<io::Error> for SshConfigError {
    fn from(e: io::Error) -> Self {
        SshConfigError::Io(e)
    }
}

impl fmt::Display for SshConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SshConfigError::Unreadable(msg) => write!(f, "ssh: {msg}"),
            SshConfigError::Ambiguous(msg) => write!(f, "config: {msg}"),
            SshConfigError::Io(e) => write!(f, "ssh: {e}"),
        }
    }
}

impl std::error::Error for SshConfigError {}

/// Pure, read-only plan for updating `~/.ssh/config` with devcroft's managed
/// block. Shared by `--diff` and `--write` so preview and actual output match
/// byte-for-byte.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshConfigPlan {
    /// Existing file contents (`None` when the file does not yet exist).
    pub before: Option<String>,
    /// Exact target contents that `--write` would atomically persist.
    pub after: String,
    /// `true` when `after` differs from `before` (or the file does not exist).
    pub changed: bool,
}

impl SshConfigPlan {
    /// Renders a minimal unified-style diff for `devcroft ssh-config --diff`.
    pub fn render_diff(&self, path: &Path) -> String {
        if !self.changed {
            return format!("no changes ({})\n", path.display());
        }
        let mut out = String::new();
        let before_str = self.before.as_deref().unwrap_or("");
        let old_label = if self.before.is_some() {
            path.display().to_string()
        } else {
            "/dev/null".to_string()
        };
        out.push_str(&format!("--- {old_label}\n+++ {}\n", path.display()));

        let old_lines: Vec<&str> = before_str.lines().collect();
        let new_lines: Vec<&str> = self.after.lines().collect();

        let mut prefix = 0usize;
        while prefix < old_lines.len()
            && prefix < new_lines.len()
            && old_lines[prefix] == new_lines[prefix]
        {
            prefix += 1;
        }
        let mut suffix = 0usize;
        while suffix < (old_lines.len() - prefix)
            && suffix < (new_lines.len() - prefix)
            && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
        {
            suffix += 1;
        }

        let ctx_before_start = prefix.saturating_sub(3);
        let old_change_end = old_lines.len() - suffix;
        let new_change_end = new_lines.len() - suffix;
        let ctx_after_end = (old_change_end + 3).min(old_lines.len());
        let trailing_ctx = ctx_after_end - old_change_end;

        let old_count = (prefix - ctx_before_start) + (old_change_end - prefix) + trailing_ctx;
        let new_count = (prefix - ctx_before_start) + (new_change_end - prefix) + trailing_ctx;
        let old_start = if old_count == 0 {
            0
        } else {
            ctx_before_start + 1
        };
        let new_start = if new_count == 0 {
            0
        } else {
            ctx_before_start + 1
        };
        out.push_str(&format!(
            "@@ -{old_start},{old_count} +{new_start},{new_count} @@\n"
        ));

        for line in &old_lines[ctx_before_start..prefix] {
            out.push_str(&format!(" {line}\n"));
        }
        for line in &old_lines[prefix..old_change_end] {
            out.push_str(&format!("-{line}\n"));
        }
        for line in &new_lines[prefix..new_change_end] {
            out.push_str(&format!("+{line}\n"));
        }
        for line in &old_lines[old_change_end..ctx_after_end] {
            out.push_str(&format!(" {line}\n"));
        }
        out
    }
}

/// Whether `path` already has the managed section installed (`doctor`'s
/// "ssh config managed-section state" check).
pub fn is_installed(path: &Path) -> bool {
    std::fs::read_to_string(path)
        .map(|contents| contents.contains(BEGIN_MARKER))
        .unwrap_or(false)
}

/// Renders the managed block on its own (no markers) — what `ssh-config`
/// prints with no `--write`.
pub fn render(identity_file: &str) -> String {
    format!(
        "Host *.devcroft\n  ProxyCommand devcroft proxy %n\n  IdentityFile {identity_file}\n  StrictHostKeyChecking no\n  UserKnownHostsFile /dev/null\n"
    )
}

/// Purely computes the target `~/.ssh/config` content without writing anything
/// or generating keys (`add-ux-diagnostics-phase2` D1).
///
/// Refuses unreadable files (never treating them as empty) and refuses
/// unmatched, inverted, or duplicated devcroft marker blocks.
pub fn plan_managed_section(
    path: &Path,
    identity_file: &str,
) -> Result<SshConfigPlan, SshConfigError> {
    let before = match std::fs::read_to_string(path) {
        Ok(contents) => Some(contents),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(SshConfigError::Unreadable(format!(
                "cannot read {}: {e}; refusing to treat it as empty",
                path.display()
            )));
        }
    };

    let existing = before.as_deref().unwrap_or("");
    let begin_count = existing.matches(BEGIN_MARKER).count();
    let end_count = existing.matches(END_MARKER).count();
    let block = format!("{BEGIN_MARKER}\n{}{END_MARKER}\n", render(identity_file));

    let after = match (begin_count, end_count) {
        (0, 0) => {
            let mut out = existing.to_string();
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&block);
            out
        }
        (1, 1) => {
            let start = existing.find(BEGIN_MARKER).expect("begin_count == 1");
            let end = existing.find(END_MARKER).expect("end_count == 1");
            if start >= end {
                return Err(SshConfigError::Ambiguous(format!(
                    "{} has devcroft end marker before begin marker; fix the markers manually before running `devcroft ssh-config`",
                    path.display()
                )));
            }
            let end = end + END_MARKER.len();
            let mut out = String::with_capacity(existing.len() + block.len());
            out.push_str(&existing[..start]);
            out.push_str(&block);
            // Drop one trailing newline off the old end marker line so
            // re-running this doesn't accumulate blank lines between the
            // managed section and whatever follows it.
            let rest = existing[end..]
                .strip_prefix('\n')
                .unwrap_or(&existing[end..]);
            out.push_str(rest);
            out
        }
        _ => {
            return Err(SshConfigError::Ambiguous(format!(
                "{} has ambiguous devcroft markers ({begin_count} begin, {end_count} end); fix them manually before running `devcroft ssh-config`",
                path.display()
            )));
        }
    };

    let changed = before.as_deref() != Some(after.as_str());
    Ok(SshConfigPlan {
        before,
        after,
        changed,
    })
}

/// Inserts or updates the marker-delimited managed section in the file at
/// `path`, creating it (and its parent dir) if neither exists yet.
/// Validates unreadable/ambiguous configs first and persists atomically via
/// temp-file + `sync_all` + `rename`.
pub fn write_managed_section(path: &Path, identity_file: &str) -> Result<(), SshConfigError> {
    let plan = plan_managed_section(path, identity_file)?;
    let existing_mode = std::fs::metadata(path).ok().map(|m| m.permissions().mode());

    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    if !parent.exists() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
    }

    let pid = std::process::id();
    let mut seq = 0u32;
    let (tmp_path, mut tmp_file) = loop {
        let candidate = parent.join(format!(".devcroft-ssh-config-{pid}-{seq}.tmp"));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&candidate)
        {
            Ok(f) => break (candidate, f),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && seq < 1024 => {
                seq += 1;
            }
            Err(e) => return Err(SshConfigError::Io(e)),
        }
    };

    let write_res = (|| -> io::Result<()> {
        tmp_file.write_all(plan.after.as_bytes())?;
        tmp_file.sync_all()?;
        if let Some(mode) = existing_mode {
            tmp_file.set_permissions(std::fs::Permissions::from_mode(mode))?;
        }
        drop(tmp_file);
        std::fs::rename(&tmp_path, path)?;
        Ok(())
    })();

    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(SshConfigError::Io(e));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_matches_design_decision_3s_block() {
        let out = render("~/.local/share/devcroft/id_ed25519");
        assert_eq!(
            out,
            "Host *.devcroft\n  ProxyCommand devcroft proxy %n\n  IdentityFile ~/.local/share/devcroft/id_ed25519\n  StrictHostKeyChecking no\n  UserKnownHostsFile /dev/null\n"
        );
    }

    #[test]
    fn write_creates_a_fresh_file_with_the_managed_block() {
        let dir =
            std::env::temp_dir().join(format!("devcroft-sshconfig-fresh-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("config");

        write_managed_section(&path, "~/.local/share/devcroft/id_ed25519").unwrap();

        let contents = std::fs::read_to_string(&path).unwrap();
        assert!(contents.contains(BEGIN_MARKER));
        assert!(contents.contains(END_MARKER));
        assert!(contents.contains("Host *.devcroft"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_is_idempotent() {
        let dir =
            std::env::temp_dir().join(format!("devcroft-sshconfig-idem-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config");

        write_managed_section(&path, "~/.local/share/devcroft/id_ed25519").unwrap();
        let first = std::fs::read_to_string(&path).unwrap();
        write_managed_section(&path, "~/.local/share/devcroft/id_ed25519").unwrap();
        let second = std::fs::read_to_string(&path).unwrap();

        assert_eq!(first, second);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_preserves_content_outside_the_markers_and_updates_inside() {
        let dir = std::env::temp_dir().join(format!(
            "devcroft-sshconfig-preserve-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config");
        std::fs::write(&path, "Host example\n  HostName example.com\n  User me\n").unwrap();

        write_managed_section(&path, "~/.local/share/devcroft/id_ed25519").unwrap();
        write_managed_section(&path, "/different/path").unwrap();

        let contents = std::fs::read_to_string(&path).unwrap();
        assert!(contents.contains("Host example\n  HostName example.com\n  User me\n"));
        assert!(contents.contains("IdentityFile /different/path"));
        assert!(!contents.contains("id_ed25519"));
        assert_eq!(contents.matches(BEGIN_MARKER).count(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
