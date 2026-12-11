//! The per-sandbox Homebrew prefix `/opt/zb/<id>` (research only).
//!
//! Compiled into a session's policy only behind the non-default
//! `research-brew` feature, and only on macOS. A `brew` applet built on
//! zerobrew relocates bottles into a prefix of at most 12 characters so
//! every load-path rewrite fits in place. `/opt/zb/` plus a 4-character id
//! is exactly 12.
//!
//! Measured on macOS 15.8.3 (the zerobrew signer spike): Seatbelt refuses an
//! exec or a dyld load whose path passes through `/opt/zb/<id>` even when
//! the link's target is inside the workspace grant. So the prefix is a real
//! directory under `/opt/zb`, granted read-write with origin `brew:prefix`,
//! and never a link into the workspace.
//!
//! The owner creates `/opt/zb` once (`sudo mkdir /opt/zb && sudo chown
//! $USER /opt/zb`). Without it, `up` prints one warning and grants nothing.
//!
//! zerobrew's own state (database, cache, locks) lives in
//! `<prefix>/.zerobrew`, inside the same grant, so [`wipe`] and [`remove`]
//! take the whole layer with them (`add-brew-package-layer` D3).

use std::path::{Path, PathBuf};

/// The directory every sandbox prefix lives in.
pub const ROOT: &str = "/opt/zb";

/// The file inside a prefix naming the sandbox that owns it.
pub const OWNER_FILE: &str = ".devcroft-sandbox";

/// The hosts brew needs, measured on 2026-12-11 (`add-brew-package-layer`
/// task 4.4): the formula API, the bottle registry, and the host `ghcr.io`
/// redirects blob downloads to. Without the third, a bottle download fails
/// after the registry's redirect. Allowed by default in a sandbox with a
/// prefix, with origin `brew:network` (D8). Exact names, no wildcard.
pub const HOSTS: &[&str] = &[
    "formulae.brew.sh",
    "ghcr.io",
    "pkg-containers.githubusercontent.com",
];

/// zerobrew's root inside a prefix: its database, cache and locks.
pub const ZEROBREW_DIR: &str = ".zerobrew";

/// zerobrew's root for `prefix`.
pub fn zerobrew_root(prefix: &Path) -> PathBuf {
    prefix.join(ZEROBREW_DIR)
}

/// Whether `prefix`'s owner file names this sandbox. False when the file is
/// missing, unreadable or names another sandbox.
pub fn owned_by(prefix: &Path, project_root: &Path, sandbox: &str) -> bool {
    std::fs::read_to_string(prefix.join(OWNER_FILE))
        .is_ok_and(|have| have == owner_record(project_root, sandbox))
}

/// Empty `prefix`, keeping its owner file: what `up --recreate` does, so the
/// new generation starts with no formulae and the same id stays reserved.
/// Never follows a link: a link is removed, not its target. Directories a
/// bottle shipped without write permission are made writable first.
pub fn wipe(prefix: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(prefix)? {
        let entry = entry?;
        if entry.file_name() == OWNER_FILE {
            continue;
        }
        remove_tree(&entry.path())?;
    }
    Ok(())
}

/// Prefixes under `root` whose owner file names a sandbox `exists` says is
/// gone (`doctor`). A directory with no readable owner file is listed too,
/// with an empty name. Returns `(prefix, project root, sandbox name)`.
pub fn orphans(
    root: &Path,
    exists: impl Fn(&Path, &str) -> bool,
) -> Vec<(PathBuf, String, String)> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let record = std::fs::read_to_string(path.join(OWNER_FILE)).unwrap_or_default();
        let mut lines = record.lines();
        let (project, name) = (lines.next().unwrap_or(""), lines.next().unwrap_or(""));
        if name.is_empty() || !exists(Path::new(project), name) {
            out.push((path, project.to_owned(), name.to_owned()));
        }
    }
    out.sort();
    out
}

/// The kegs in `prefix`'s `Cellar`, as `(formula, version)` from the
/// directory names alone, sorted: what `status` shows. Never reads
/// zerobrew's database, which the session can write, and never follows a
/// link.
pub fn installed(prefix: &Path) -> Vec<(String, String)> {
    let dirs = |p: &Path| -> Vec<String> {
        std::fs::read_dir(p)
            .map(|rd| {
                rd.flatten()
                    .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default()
    };
    let cellar = prefix.join("Cellar");
    let mut out: Vec<(String, String)> = dirs(&cellar)
        .into_iter()
        .flat_map(|name| {
            dirs(&cellar.join(&name))
                .into_iter()
                .map(move |version| (name.clone(), version))
        })
        .collect();
    out.sort();
    out
}

/// Whether `prefix` is a devcroft brew prefix: directly under [`ROOT`],
/// with its owner file. A provider's own `HOMEBREW_PREFIX` (for example
/// `/opt/homebrew`) isn't.
pub fn is_sandbox_prefix(prefix: &Path) -> bool {
    prefix.parent() == Some(Path::new(ROOT)) && prefix.join(OWNER_FILE).is_file()
}

/// The line the keeper writes to its log after the lifecycle hooks ran,
/// naming the kegs that appeared while they ran, as a JSON array of
/// `[formula, version]` (task 4.11, design D9). The keeper writes it before
/// it starts any service or admits any session, and neutralizes the same
/// prefix in the hooks' relayed output, so the first such line is the
/// keeper's own.
pub const HOOK_INSTALLS_LINE: &str = "devcroft-brew-hook-installs: ";

/// File in the sandbox's state directory, which the sandbox can't read or
/// write, recording the kegs a lifecycle hook installed.
pub const HOOK_RECORD: &str = "brew-hook-installs.json";

/// A keg: `(formula, version)`.
pub type Keg = (String, String);

/// The kegs in `after` that weren't in `before`.
pub fn new_kegs(before: &[Keg], after: &[Keg]) -> Vec<Keg> {
    after
        .iter()
        .filter(|k| !before.contains(k))
        .cloned()
        .collect()
}

/// The keeper's claim: the first [`HOOK_INSTALLS_LINE`] in `log`, parsed.
pub fn hook_claim(log: &str) -> Vec<Keg> {
    log.lines()
        .find_map(|l| l.strip_prefix(HOOK_INSTALLS_LINE))
        .and_then(|json| serde_json::from_str(json).ok())
        .unwrap_or_default()
}

/// What `up` records as hook-installed: the keeper's claim, limited to the
/// kegs `up` itself saw appear between its snapshot before the keeper
/// started (`pre`) and now. A claim can't attribute a keg that was there
/// before this `up`.
pub fn attribute(claim: &[Keg], pre: &[Keg], now: &[Keg]) -> Vec<Keg> {
    let appeared = new_kegs(pre, now);
    let mut out: Vec<Keg> = claim
        .iter()
        .filter(|k| appeared.contains(k))
        .cloned()
        .collect();
    out.sort();
    out.dedup();
    out
}

/// The hook-installed kegs recorded at `path`; empty when there's no
/// record or it doesn't parse.
pub fn read_hook_record(path: &Path) -> Vec<Keg> {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// Merge `added` into the record at `path`, keeping only kegs still in
/// `now` (a recreate wipes the prefix, and an uninstall removes a keg).
pub fn update_hook_record(path: &Path, added: &[Keg], now: &[Keg]) -> std::io::Result<()> {
    let mut kegs: Vec<Keg> = read_hook_record(path)
        .into_iter()
        .chain(added.iter().cloned())
        .filter(|k| now.contains(k))
        .collect();
    kegs.sort();
    kegs.dedup();
    if kegs.is_empty() {
        return match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec(&kegs)?)?;
    std::fs::rename(&tmp, path)
}

/// Delete `prefix` whole, owner file included: what `rm` does.
pub fn remove(prefix: &Path) -> std::io::Result<()> {
    remove_tree(prefix)
}

fn remove_tree(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.is_dir() {
        return std::fs::remove_file(path);
    }
    let mode = meta.permissions().mode();
    if mode & 0o700 != 0o700 {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode | 0o700))?;
    }
    for entry in std::fs::read_dir(path)? {
        remove_tree(&entry?.path())?;
    }
    std::fs::remove_dir(path)
}

/// Four characters from `[a-z2-7]`, derived from the project root and
/// sandbox name: stable across `up`, distinct between sandboxes with
/// probability 1 - 2^-20 per pair. A collision is detected by the owner
/// file and refused, never shared.
pub fn id(project_root: &Path, sandbox: &str) -> String {
    use sha2::{Digest, Sha256};
    const ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
    let mut h = Sha256::new();
    h.update(project_root.as_os_str().as_encoded_bytes());
    h.update([0u8]);
    h.update(sandbox.as_bytes());
    let digest = h.finalize();
    let bits = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]);
    (0..4)
        .map(|i| ALPHABET[((bits >> (27 - 5 * i)) & 31) as usize] as char)
        .collect()
}

/// What the owner file holds for this sandbox.
fn owner_record(project_root: &Path, sandbox: &str) -> String {
    format!("{}\n{sandbox}\n", project_root.display())
}

/// Why a prefix could not be prepared.
#[derive(Debug)]
pub enum PrefixError {
    /// `/opt/zb` is absent: not an error, the feature is simply off here.
    RootMissing,
    /// Anything else, with the path named.
    Refused(String),
}

/// Create or reuse `<root>/<id>` for this sandbox and return its path.
///
/// Refuses, naming the path, when `root` or the prefix is a symlink, is not
/// owned by the current user, is writable by group or others, or belongs to
/// another sandbox. `root` is a parameter only so tests can use a temporary
/// directory; `up` passes [`ROOT`].
pub fn prepare(root: &Path, project_root: &Path, sandbox: &str) -> Result<PathBuf, PrefixError> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};

    let uid = nix_uid();
    let check = |path: &Path| -> Result<(), PrefixError> {
        let meta = std::fs::symlink_metadata(path)
            .map_err(|e| PrefixError::Refused(format!("{}: {e}", path.display())))?;
        if meta.file_type().is_symlink() {
            return Err(PrefixError::Refused(format!(
                "{} is a symlink; the brew prefix must be a real directory",
                path.display()
            )));
        }
        if !meta.is_dir() {
            return Err(PrefixError::Refused(format!(
                "{} is not a directory",
                path.display()
            )));
        }
        if meta.uid() != uid {
            return Err(PrefixError::Refused(format!(
                "{} is owned by uid {}, not by the current user (uid {uid})",
                path.display(),
                meta.uid()
            )));
        }
        if meta.mode() & 0o022 != 0 {
            return Err(PrefixError::Refused(format!(
                "{} is writable by group or others (mode {:o})",
                path.display(),
                meta.mode() & 0o7777
            )));
        }
        Ok(())
    };

    match std::fs::symlink_metadata(root) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(PrefixError::RootMissing),
        _ => check(root)?,
    }
    let prefix = root.join(id(project_root, sandbox));
    if prefix.as_os_str().len() > 12 && root == Path::new(ROOT) {
        return Err(PrefixError::Refused(format!(
            "{} is longer than 12 characters",
            prefix.display()
        )));
    }
    match std::fs::DirBuilder::new().mode(0o755).create(&prefix) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(PrefixError::Refused(format!("{}: {e}", prefix.display()))),
    }
    // After create: whatever is there now is what gets granted.
    check(&prefix)?;

    let owner = prefix.join(OWNER_FILE);
    let want = owner_record(project_root, sandbox);
    match std::fs::read_to_string(&owner) {
        Ok(have) if have == want => {}
        Ok(have) => {
            return Err(PrefixError::Refused(format!(
                "{} belongs to another sandbox ({}); remove it or rename this sandbox",
                prefix.display(),
                have.lines().collect::<Vec<_>>().join(", ")
            )));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let empty = std::fs::read_dir(&prefix)
                .map_err(|e| PrefixError::Refused(format!("{}: {e}", prefix.display())))?
                .next()
                .is_none();
            if !empty {
                return Err(PrefixError::Refused(format!(
                    "{} is not empty and names no owner; remove it first",
                    prefix.display()
                )));
            }
            write_new(&owner, want.as_bytes())
                .map_err(|e| PrefixError::Refused(format!("{}: {e}", owner.display())))?;
        }
        Err(e) => return Err(PrefixError::Refused(format!("{}: {e}", owner.display()))),
    }
    Ok(prefix)
}

/// Create `path` exclusively, never following a link planted there.
fn write_new(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o644)
        .open(path)?
        .write_all(bytes)
}

fn nix_uid() -> u32 {
    // SAFETY: getuid has no preconditions and cannot fail.
    unsafe { libc::getuid() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A fresh 0755 directory per test, removed on drop.
    struct Root(PathBuf);
    impl Root {
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for Root {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn root() -> Root {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "dc-brew-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        Root(dir)
    }

    #[test]
    fn id_is_four_chars_and_stable() {
        let a = id(Path::new("/p"), "s");
        assert_eq!(a.len(), 4);
        assert_eq!(a, id(Path::new("/p"), "s"));
        assert_ne!(a, id(Path::new("/p"), "t"));
        assert_eq!(format!("{ROOT}/{a}").len(), 12);
    }

    #[test]
    fn missing_root_is_not_an_error() {
        let r = root();
        let missing = r.path().join("absent");
        assert!(matches!(
            prepare(&missing, Path::new("/p"), "s"),
            Err(PrefixError::RootMissing)
        ));
    }

    #[test]
    fn creates_then_reuses_own_prefix() {
        let r = root();
        let first = prepare(r.path(), Path::new("/p"), "s").unwrap();
        std::fs::write(first.join("x"), b"").unwrap();
        let again = prepare(r.path(), Path::new("/p"), "s").unwrap();
        assert_eq!(first, again);
    }

    #[test]
    fn refuses_another_sandboxs_prefix() {
        let r = root();
        let p = prepare(r.path(), Path::new("/p"), "s").unwrap();
        std::fs::write(p.join(OWNER_FILE), "/q\nother\n").unwrap();
        let err = prepare(r.path(), Path::new("/p"), "s").unwrap_err();
        assert!(matches!(err, PrefixError::Refused(m) if m.contains("another sandbox")));
    }

    #[test]
    fn refuses_unowned_non_empty_prefix() {
        let r = root();
        let p = r.path().join(id(Path::new("/p"), "s"));
        std::fs::create_dir(&p).unwrap();
        std::fs::write(p.join("stray"), b"").unwrap();
        let err = prepare(r.path(), Path::new("/p"), "s").unwrap_err();
        assert!(matches!(err, PrefixError::Refused(m) if m.contains("names no owner")));
    }

    #[test]
    fn refuses_symlinked_prefix() {
        let r = root();
        let target = r.path().join("elsewhere");
        std::fs::create_dir(&target).unwrap();
        std::os::unix::fs::symlink(&target, r.path().join(id(Path::new("/p"), "s"))).unwrap();
        let err = prepare(r.path(), Path::new("/p"), "s").unwrap_err();
        assert!(matches!(err, PrefixError::Refused(m) if m.contains("symlink")));
    }

    #[test]
    fn wipe_keeps_owner_and_removes_the_rest() {
        let r = root();
        let p = prepare(r.path(), Path::new("/p"), "s").unwrap();
        let keg = p.join("Cellar/jq/1.8.2/bin");
        std::fs::create_dir_all(&keg).unwrap();
        std::fs::write(keg.join("jq"), b"x").unwrap();
        std::fs::set_permissions(keg.join("jq"), std::fs::Permissions::from_mode(0o444)).unwrap();
        std::fs::set_permissions(&keg, std::fs::Permissions::from_mode(0o555)).unwrap();
        std::fs::create_dir_all(p.join("bin")).unwrap();
        std::os::unix::fs::symlink(keg.join("jq"), p.join("bin/jq")).unwrap();
        // A link out of the prefix: removed, its target untouched.
        let outside = r.path().join("outside");
        std::fs::write(&outside, b"keep").unwrap();
        std::os::unix::fs::symlink(&outside, p.join("escape")).unwrap();
        std::fs::create_dir_all(zerobrew_root(&p).join("db")).unwrap();

        wipe(&p).unwrap();

        let left: Vec<_> = std::fs::read_dir(&p)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, vec![std::ffi::OsString::from(OWNER_FILE)]);
        assert_eq!(std::fs::read(&outside).unwrap(), b"keep");
        assert!(owned_by(&p, Path::new("/p"), "s"));
        // Reusable after the wipe.
        assert_eq!(prepare(r.path(), Path::new("/p"), "s").unwrap(), p);
    }

    #[test]
    fn orphans_lists_prefixes_of_missing_sandboxes() {
        let r = root();
        let live = prepare(r.path(), Path::new("/p"), "live").unwrap();
        let gone = prepare(r.path(), Path::new("/p"), "gone").unwrap();
        std::fs::create_dir(r.path().join("stray")).unwrap();
        let found = orphans(r.path(), |project, name| {
            project == Path::new("/p") && name == "live"
        });
        let paths: Vec<_> = found.iter().map(|(p, _, _)| p.clone()).collect();
        assert!(paths.contains(&gone));
        assert!(paths.contains(&r.path().join("stray")));
        assert!(!paths.contains(&live));
    }

    #[test]
    fn installed_reads_cellar_directories_only() {
        let r = root();
        let p = prepare(r.path(), Path::new("/p"), "s").unwrap();
        std::fs::create_dir_all(p.join("Cellar/jq/1.8.2/bin")).unwrap();
        std::fs::create_dir_all(p.join("Cellar/oniguruma/6.9.10")).unwrap();
        std::fs::write(p.join("Cellar/stray"), b"").unwrap();
        assert_eq!(
            installed(&p),
            vec![
                ("jq".to_string(), "1.8.2".to_string()),
                ("oniguruma".to_string(), "6.9.10".to_string())
            ]
        );
    }

    fn keg(n: &str, v: &str) -> Keg {
        (n.to_string(), v.to_string())
    }

    #[test]
    fn hook_claim_takes_the_first_line_and_attribute_limits_it_to_what_appeared() {
        let log = format!(
            "[hook post_create] $ brew install jq\n\
             {HOOK_INSTALLS_LINE}[[\"jq\",\"1.8.2\"],[\"old\",\"1\"],[\"never\",\"2\"]]\n\
             {HOOK_INSTALLS_LINE}[[\"later\",\"3\"]]\n"
        );
        let claim = hook_claim(&log);
        assert_eq!(claim.len(), 3, "the first line only: {claim:?}");
        let pre = vec![keg("old", "1")];
        let now = vec![keg("jq", "1.8.2"), keg("later", "3"), keg("old", "1")];
        // `old` was there before this `up`; `never` isn't installed;
        // `later` is only in a second, ignored line.
        assert_eq!(attribute(&claim, &pre, &now), vec![keg("jq", "1.8.2")]);
        assert!(hook_claim("no marker\n").is_empty());
        assert!(hook_claim(&format!("{HOOK_INSTALLS_LINE}not json\n")).is_empty());
    }

    #[test]
    fn hook_record_merges_and_drops_kegs_that_are_gone() {
        let r = root();
        let path = r.path().join(HOOK_RECORD);
        assert!(read_hook_record(&path).is_empty());
        update_hook_record(&path, &[keg("jq", "1")], &[keg("jq", "1")]).unwrap();
        update_hook_record(
            &path,
            &[keg("tree", "2")],
            &[keg("jq", "1"), keg("tree", "2")],
        )
        .unwrap();
        assert_eq!(
            read_hook_record(&path),
            vec![keg("jq", "1"), keg("tree", "2")]
        );
        // jq uninstalled.
        update_hook_record(&path, &[], &[keg("tree", "2")]).unwrap();
        assert_eq!(read_hook_record(&path), vec![keg("tree", "2")]);
        // Prefix wiped.
        update_hook_record(&path, &[], &[]).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn remove_deletes_the_prefix() {
        let r = root();
        let p = prepare(r.path(), Path::new("/p"), "s").unwrap();
        std::fs::create_dir_all(p.join("lib")).unwrap();
        remove(&p).unwrap();
        assert!(!p.exists());
        assert!(!owned_by(&p, Path::new("/p"), "s"));
    }

    #[test]
    fn refuses_group_writable_root() {
        let r = root();
        std::fs::set_permissions(r.path(), std::fs::Permissions::from_mode(0o775)).unwrap();
        let err = prepare(r.path(), Path::new("/p"), "s").unwrap_err();
        assert!(matches!(err, PrefixError::Refused(m) if m.contains("group or others")));
    }
}
