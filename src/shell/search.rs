//! The `PATH` tier of the shell order and the store test behind it, as plain
//! `std` code shared word for word with the VM guest keeper
//! (`experiments/microvm/guest-keeper`, `align-vm-runtime-with-native` 4.1),
//! so a guest cannot pick its shell by a different rule. Native sandboxes
//! enter through [`super::resolve`].

use std::path::{Path, PathBuf};

/// The store root every nix-backed provider materializes into.
const STORE_PREFIX: &str = "/nix/store";

/// The first executable `name` on `path` that is in the store or inside one of
/// `grants`: its canonical path, and the store entry or grant it lives under.
pub fn on_path(path: &str, name: &str, grants: &[impl AsRef<Path>]) -> Option<(PathBuf, PathBuf)> {
    for dir in path.split(':').filter(|d| !d.is_empty()) {
        let candidate = Path::new(dir).join(name);
        if !is_executable_file(&candidate) {
            continue;
        }
        // Canonicalized before the store test, so a `.flox/run/...`
        // symlink is judged by what it points at — and so the path
        // recorded in `meta.json` is the store path itself, which
        // `up --recreate` cannot repoint out from under a client.
        let real = candidate.canonicalize().unwrap_or(candidate);
        // The store first, so a store-backed shell keeps reporting its own
        // store entry as the grant rather than the broader `/nix/store` a
        // provider declares — narrower, and unchanged from before.
        if let Some(root) = store_root(&real).or_else(|| granted_root(&real, grants)) {
            return Some((real, root));
        }
    }
    None
}

/// The grant `candidate` lives under, if any — the generalized form of
/// [`store_root`].
///
/// Compares canonicalized paths on both sides so a declared grant that is
/// itself a symlink (macOS's `/tmp` → `/private/tmp` being the case this
/// project keeps meeting) matches the resolved candidate.
pub fn granted_root(candidate: &Path, grants: &[impl AsRef<Path>]) -> Option<PathBuf> {
    grants.iter().find_map(|g| {
        let root = g.as_ref();
        let real_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        candidate.starts_with(&real_root).then_some(real_root)
    })
}

/// `/nix/store/<hash>-<name>/any/deeper/path` → `/nix/store/<hash>-<name>`.
///
/// `None` for anything outside the store, which is what keeps a host path
/// from being granted by this route.
pub fn store_root(path: &Path) -> Option<PathBuf> {
    let rest = path.strip_prefix(STORE_PREFIX).ok()?;
    let first = rest.components().next()?;
    Some(Path::new(STORE_PREFIX).join(first))
}

pub fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}
