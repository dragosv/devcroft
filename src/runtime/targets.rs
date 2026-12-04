//! Rule B's one target per base name (`add-own-userland` D4), as plain
//! `std` code shared word for word with the VM guest keeper
//! (`experiments/microvm/guest-keeper`, `align-vm-runtime-with-native` 5.5),
//! so `/bin/<name>` in a guest cannot follow a different rule from
//! `/bin/<name>` in a native sandbox. [`super::namespace::compute`] is the
//! native entry point.

use std::path::{Path, PathBuf};

/// The target of every name in `names` that has one. `sh` is the resolved
/// shell; any other name is its first executable hit on `path` that lies
/// inside a grant. A runtime hit stays the runtime's link, never the binary
/// it points at: the link's name is what selects the utility.
pub fn compute(
    names: &[&str],
    path: &str,
    shell: &Path,
    runtime_dir: Option<&Path>,
    grants: &[PathBuf],
) -> Vec<(String, PathBuf)> {
    let target = |name: &str| -> Option<PathBuf> {
        if name == "sh" {
            return Some(shell.to_path_buf());
        }
        path.split(':').filter(|d| !d.is_empty()).find_map(|dir| {
            let candidate = Path::new(dir).join(name);
            if runtime_dir == Some(Path::new(dir)) {
                return candidate.symlink_metadata().is_ok().then_some(candidate);
            }
            let real = candidate.canonicalize().ok()?;
            (is_executable_file(&real) && grants.iter().any(|g| real.starts_with(g)))
                .then_some(real)
        })
    };
    names
        .iter()
        .filter_map(|n| Some(((*n).to_owned(), target(n)?)))
        .collect()
}

fn is_executable_file(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}
