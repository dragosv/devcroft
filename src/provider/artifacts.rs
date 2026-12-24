//! The artifact store shared by artifact-tier providers that materialize
//! immutable objects (`add-mise-provider` M4, `add-pixi-provider` P3).
//!
//! Each provider owns `~/.local/share/devcroft-artifacts/<provider>/`, a
//! sibling of devcroft's baseline-denied data directory. An object is a
//! directory named by a 64-hex-digit recipe hash. A sandbox's `Meta` naming
//! the id is the only reference; `rm` sweeps what nothing names, under an
//! exclusive store lock that every `up` holds shared from acquiring its object
//! until its `Meta` is written.
use super::ProviderError;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// Every provider's store lives under this directory, so a manifest write
/// grant is checked against it once for all of them.
pub(crate) const ARTIFACTS_DIR: &str = ".local/share/devcroft-artifacts";

/// Store name for immutable embedded runtime objects (`pin-runtime-artifact-binary`).
pub(crate) const RUNTIME_STORE: &str = "runtime";

/// Store name for immutable agent recipe objects (`add-agent-packages`).
pub(crate) const AGENT_STORE: &str = "agents";

/// Providers and stores whose objects live in the store and are swept by `rm`.
pub(crate) const STORE_PROVIDERS: &[&str] = &["mise", "pixi", RUNTIME_STORE, AGENT_STORE];

fn fail(provider: &str, message: impl std::fmt::Display) -> ProviderError {
    ProviderError::ResolutionFailed(format!("{provider}: {message}"))
}

/// `path` with its existing ancestors canonicalized, so a symlinked home
/// compares equal to the path a grant resolves to.
fn canonical_prefix(path: PathBuf) -> Result<PathBuf, String> {
    let mut ancestor = path.as_path();
    let mut missing = vec![];
    while !ancestor.exists() {
        missing.push(
            ancestor
                .file_name()
                .ok_or("invalid artifact root")?
                .to_owned(),
        );
        ancestor = ancestor.parent().ok_or("invalid artifact root")?;
    }
    let mut real = ancestor.canonicalize().map_err(|e| e.to_string())?;
    for part in missing.into_iter().rev() {
        real.push(part);
    }
    Ok(real)
}

/// The directory holding every provider's store.
pub(crate) fn artifacts_root() -> Result<PathBuf, ProviderError> {
    let home = std::env::var_os("HOME").ok_or_else(|| fail("artifacts", "HOME is not set"))?;
    canonical_prefix(PathBuf::from(home).join(ARTIFACTS_DIR)).map_err(|e| fail("artifacts", e))
}

/// One provider's store.
pub(crate) fn root(provider: &str) -> Result<PathBuf, ProviderError> {
    Ok(artifacts_root()?.join(provider))
}

/// Directory of an immutable runtime artifact object (`~/.local/share/devcroft-artifacts/runtime/<id>`).
pub fn runtime_object_dir(id: &str) -> Result<PathBuf, ProviderError> {
    if !is_object_id(id) {
        return Err(fail(RUNTIME_STORE, format!("`{id}` is not an object ID")));
    }
    Ok(root(RUNTIME_STORE)?.join(id))
}

pub(crate) struct StoreLock(std::fs::File);
impl Drop for StoreLock {
    fn drop(&mut self) {
        // SAFETY: unlocking a descriptor this value owns.
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

pub(crate) fn lock(path: &Path, exclusive: bool) -> Result<StoreLock, ProviderError> {
    let err = |e: std::io::Error| fail("artifacts", format!("{}: {e}", path.display()));
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(err)?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .map_err(err)?;
    let op = if exclusive {
        libc::LOCK_EX
    } else {
        libc::LOCK_SH
    };
    // SAFETY: flock on a descriptor `file` owns for the call.
    if unsafe { libc::flock(file.as_raw_fd(), op) } != 0 {
        return Err(err(std::io::Error::last_os_error()));
    }
    Ok(StoreLock(file))
}

/// The shared lock an `up` holds from acquiring its object until its `Meta`
/// is written.
pub(crate) fn lease(provider: &str) -> Result<StoreLock, ProviderError> {
    lock(&root(provider)?.join(".store.lock"), false)
}

pub(crate) fn is_object_id(name: &str) -> bool {
    name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The object a set of provider grants lives in, if any.
pub(crate) fn object_id(provider: &str, grants: &[String]) -> Option<String> {
    let store = root(provider).ok()?;
    grants.iter().find_map(|grant| {
        let part = Path::new(grant)
            .strip_prefix(&store)
            .ok()?
            .components()
            .next()?
            .as_os_str()
            .to_str()?;
        is_object_id(part).then(|| part.to_owned())
    })
}

/// Remove every object of `provider` that no recorded `Meta` (or explicit agent pin) names.
pub(crate) fn sweep(provider: &str) -> Result<(), ProviderError> {
    let store = root(provider)?;
    if !store.exists() {
        return Ok(());
    }
    let _lock = lock(&store.join(".store.lock"), true)?;
    let references = crate::lifecycle::recorded_artifact_objects()
        .map_err(|e| fail(provider, format!("reading object references: {e}")))?;
    if provider == AGENT_STORE {
        return crate::agent_package::AgentStore::open_at(store)
            .sweep_locked(&references)
            .map_err(|e| fail(provider, e));
    }
    sweep_unreferenced(provider, &store, &references)
}

/// Remove every object, published or not, that no recorded `Meta` names, and
/// its per-object lock file. The caller holds the store lock exclusively, so
/// no `up` sits between acquiring an object and recording it.
pub(crate) fn sweep_unreferenced(
    provider: &str,
    store: &Path,
    references: &BTreeSet<String>,
) -> Result<(), ProviderError> {
    let err = |e: std::io::Error| fail(provider, e);
    for entry in std::fs::read_dir(store).map_err(err)? {
        let entry = entry.map_err(err)?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_object_id(&name) && !references.contains(&name) {
            remove_object(&entry.path()).map_err(err)?;
        } else if name
            .strip_prefix('.')
            .and_then(|n| n.strip_suffix(".lock"))
            .is_some_and(|id| is_object_id(id) && !references.contains(id))
        {
            std::fs::remove_file(entry.path()).map_err(err)?;
        }
    }
    Ok(())
}

/// Parse `X.Y.Z` from the first word of a `--version` line, after an optional
/// leading program name (`pixi 0.84.2`) or `v`.
pub(crate) fn release(provider: &str, text: &str) -> Result<(u32, u32, u32), ProviderError> {
    let word = text
        .split_whitespace()
        .find(|w| {
            w.trim_start_matches('v')
                .starts_with(|c: char| c.is_ascii_digit())
        })
        .unwrap_or("")
        .trim_start_matches('v');
    let parts: Vec<_> = word
        .split('.')
        .map(str::parse::<u32>)
        .collect::<Result<_, _>>()
        .map_err(|_| fail(provider, "version is not a numeric release"))?;
    match parts.as_slice() {
        [a, b, c] => Ok((*a, *b, *c)),
        _ => Err(fail(provider, "version is not a numeric release")),
    }
}

/// Digest installed bytes without executing them. Refuse escaping symlinks so
/// neither a receipt nor a grant legitimizes a host-path injection.
pub(crate) fn installed_digest(provider: &str, root: &Path) -> Result<String, ProviderError> {
    fn visit(
        provider: &str,
        path: &Path,
        root: &Path,
        canon_root: &Path,
        digest: &mut Sha256,
    ) -> Result<(), ProviderError> {
        let err = |e: std::io::Error| fail(provider, format!("{}: {e}", path.display()));
        let metadata = std::fs::symlink_metadata(path).map_err(err)?;
        let name = path
            .strip_prefix(root)
            .unwrap_or(path)
            .as_os_str()
            .as_encoded_bytes();
        digest.update((name.len() as u64).to_be_bytes());
        digest.update(name);
        digest.update(metadata.permissions().mode().to_be_bytes());
        if metadata.file_type().is_symlink() {
            digest.update(b"symlink");
            let target = path.canonicalize().map_err(err)?;
            if !target.starts_with(canon_root) {
                return Err(fail(
                    provider,
                    format!("installed symlink {} escapes its object", path.display()),
                ));
            }
            digest.update(
                std::fs::read_link(path)
                    .map_err(err)?
                    .as_os_str()
                    .as_encoded_bytes(),
            );
        } else if metadata.is_dir() {
            digest.update(b"directory");
            let mut children = std::fs::read_dir(path)
                .map_err(err)?
                .map(|e| e.map(|v| v.path()))
                .collect::<Result<Vec<_>, _>>()
                .map_err(err)?;
            children.sort();
            for child in children {
                visit(provider, &child, root, canon_root, digest)?;
            }
        } else if metadata.is_file() {
            digest.update(b"file");
            digest.update(metadata.len().to_be_bytes());
            digest.update(std::fs::read(path).map_err(err)?);
        } else {
            return Err(fail(
                provider,
                format!("unsupported installed special file {}", path.display()),
            ));
        }
        Ok(())
    }
    // Names are digested relative to `root` as given; a link's target is
    // compared canonically, so against the canonical root (a store under
    // macOS `/var` -> `/private/var`).
    let canon_root = root
        .canonicalize()
        .map_err(|e| fail(provider, format!("{}: {e}", root.display())))?;
    let mut digest = Sha256::new();
    visit(provider, root, root, &canon_root, &mut digest)?;
    Ok(digest
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// The name of an object's receipt: its content digest, written last. An
/// object without one is unpublished, whatever else it holds.
pub(crate) const RECEIPT: &str = "complete.sha256";

/// The policy an object's installer ran under, written before the receipt,
/// so every published object built confined has one. `policy --render`
/// shows it (`add-confined-materialization` 1.6): the rendering is of what
/// was applied, never recomputed.
pub(crate) const POLICY_RECORD: &str = "materialization.json";

/// The recorded materialization policy of `provider`'s published object
/// `id`. `None` when the object is unpublished or was installed host-side,
/// before confined materialization, and so has no record.
pub fn materialization_record(
    provider: &str,
    id: &str,
) -> Result<Option<crate::policy::CompiledPolicy>, ProviderError> {
    if !is_object_id(id) {
        return Err(fail(provider, format!("`{id}` is not an object ID")));
    }
    let object = root(provider)?.join(id);
    if !object.join(RECEIPT).is_file() {
        return Ok(None);
    }
    let path = object.join(POLICY_RECORD);
    match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| fail(provider, format!("{}: {e}", path.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(fail(provider, format!("{}: {e}", path.display()))),
    }
}

/// Removes an object, published or not. A sealed object's content is
/// read-only, and a directory without write permission can't have its
/// entries unlinked, so write permission is restored first. Symlinks are
/// never followed.
pub(crate) fn remove_object(path: &Path) -> std::io::Result<()> {
    fn writable(path: &Path) -> std::io::Result<()> {
        let metadata = std::fs::symlink_metadata(path)?;
        if !metadata.is_dir() {
            return Ok(());
        }
        let mode = metadata.permissions().mode();
        if mode & 0o200 == 0 {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode | 0o700))?;
        }
        for entry in std::fs::read_dir(path)? {
            writable(&entry?.path())?;
        }
        Ok(())
    }
    match writable(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        other => other?,
    }
    std::fs::remove_dir_all(path)
}

/// What a confined installer left, checked and published host-side
/// (`add-confined-materialization` C4).
pub(crate) struct Seal<'a> {
    pub provider: &'a str,
    /// The object, built in place at its final path: an installed prefix
    /// embeds its absolute path (Conda's prefix replacement), so it can't be
    /// moved after installing. Unpublished until the receipt exists.
    pub object: &'a Path,
    /// The installed content inside it: what is checked, made read-only and
    /// digested, and what sandboxes are granted.
    pub content: &'a Path,
    /// The staged copies of the inputs, with the bytes each must still hold.
    pub inputs: &'a [(PathBuf, &'a [u8])],
    /// The policy the installer ran under (`materialize::Finished::policy`),
    /// recorded as [`POLICY_RECORD`].
    pub policy: &'a crate::policy::CompiledPolicy,
}

/// Checks `seal.content`, makes it read-only, and publishes `seal.object`
/// by renaming its receipt into place. The caller holds the object's
/// exclusive lock, which `_lock` stands for. Returns the digest. On any
/// refusal nothing is published; the caller discards the object
/// ([`remove_object`]).
pub(crate) fn seal(seal: &Seal<'_>, _lock: &StoreLock) -> Result<String, ProviderError> {
    let Seal {
        provider,
        object,
        content,
        inputs,
        policy,
    } = *seal;
    let refuse = |what: String| fail(provider, format!("{what}; no object was published"));
    for (path, expected) in inputs {
        if std::fs::read(path).ok().as_deref() != Some(*expected) {
            return Err(refuse(format!(
                "the installer changed its input {}",
                path.display()
            )));
        }
    }
    let content_root = content
        .canonicalize()
        .map_err(|e| refuse(format!("{}: {e}", content.display())))?;
    let object_root = object
        .canonicalize()
        .map_err(|e| refuse(format!("{}: {e}", object.display())))?;
    if !content_root.starts_with(&object_root) {
        return Err(refuse(format!(
            "{} is not inside its object",
            content.display()
        )));
    }

    // Hard-linked files: every link must be inside the object, or a write
    // elsewhere would change a published file (and making this one
    // read-only would change the other).
    let mut linked: std::collections::BTreeMap<(u64, u64), (u64, u64, PathBuf)> =
        Default::default();
    check_tree(provider, &content_root, &content_root, &mut linked)?;
    if linked.values().any(|(seen, nlink, _)| seen < nlink) {
        count_links(&object_root, &content_root, &mut linked)
            .map_err(|e| refuse(format!("{}: {e}", object.display())))?;
    }
    if let Some((_, _, path)) = linked.values().find(|(seen, nlink, _)| seen < nlink) {
        return Err(refuse(format!(
            "{} is hard-linked to a file outside its object",
            path.display()
        )));
    }

    read_only(&content_root).map_err(|e| refuse(format!("{}: {e}", content.display())))?;
    let digest = installed_digest(provider, &content_root)?;
    let record = serde_json::to_vec_pretty(policy).expect("CompiledPolicy serializes");
    std::fs::write(object.join(POLICY_RECORD), record)
        .map_err(|e| refuse(format!("{}: {e}", object.join(POLICY_RECORD).display())))?;
    let pending = object.join("complete.pending");
    let receipt = object.join(RECEIPT);
    std::fs::write(&pending, &digest)
        .and_then(|()| std::fs::rename(&pending, &receipt))
        .map_err(|e| refuse(format!("{}: {e}", receipt.display())))?;
    Ok(digest)
}

/// Refuses setuid and setgid files, special files, and symlinks that dangle
/// or resolve outside `root`; records each hard-linked file.
fn check_tree(
    provider: &str,
    path: &Path,
    root: &Path,
    linked: &mut std::collections::BTreeMap<(u64, u64), (u64, u64, PathBuf)>,
) -> Result<(), ProviderError> {
    use std::os::unix::fs::MetadataExt;
    let refuse = |what: &str| {
        fail(
            provider,
            format!("{} {what}; no object was published", path.display()),
        )
    };
    let metadata = std::fs::symlink_metadata(path).map_err(|e| refuse(&e.to_string()))?;
    let kind = metadata.file_type();
    if kind.is_symlink() {
        match path.canonicalize() {
            Ok(target) if target.starts_with(root) => {}
            Ok(target) => {
                return Err(refuse(&format!(
                    "is a symlink resolving outside its object, to {}",
                    target.display()
                )));
            }
            Err(_) => return Err(refuse("is a symlink that resolves to nothing")),
        }
    } else if kind.is_dir() {
        for entry in std::fs::read_dir(path).map_err(|e| refuse(&e.to_string()))? {
            let entry = entry.map_err(|e| refuse(&e.to_string()))?;
            check_tree(provider, &entry.path(), root, linked)?;
        }
    } else if kind.is_file() {
        if metadata.mode() & 0o6000 != 0 {
            return Err(refuse("is setuid or setgid"));
        }
        if metadata.nlink() > 1 {
            linked
                .entry((metadata.dev(), metadata.ino()))
                .or_insert((0, metadata.nlink(), path.to_path_buf()))
                .0 += 1;
        }
    } else {
        return Err(refuse("is a device, FIFO or socket"));
    }
    Ok(())
}

/// Counts the links of the recorded files found in the rest of the object.
fn count_links(
    path: &Path,
    content: &Path,
    linked: &mut std::collections::BTreeMap<(u64, u64), (u64, u64, PathBuf)>,
) -> std::io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    if path == content {
        return Ok(());
    }
    let metadata = std::fs::symlink_metadata(path)?;
    if metadata.is_dir() {
        for entry in std::fs::read_dir(path)? {
            count_links(&entry?.path(), content, linked)?;
        }
    } else if metadata.is_file()
        && let Some(entry) = linked.get_mut(&(metadata.dev(), metadata.ino()))
    {
        entry.0 += 1;
    }
    Ok(())
}

/// Removes write permission from everything under `path`, directories
/// last, never following a symlink.
pub(crate) fn read_only(path: &Path) -> std::io::Result<()> {
    let metadata = std::fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() {
        return Ok(());
    }
    if metadata.is_dir() {
        for entry in std::fs::read_dir(path)? {
            read_only(&entry?.path())?;
        }
    }
    let mode = metadata.permissions().mode() & !0o222;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

/// What a native executable asks the loader for, read from its headers:
/// the ELF interpreter and `DT_NEEDED` names, or Mach-O dylib load commands.
/// Never runs anything, since `ldd` executes the binary's interpreter.
/// Scripts and non-native files yield nothing; unqualified binary formats
/// fail closed.
/// The host libraries a confined installer's binary itself loads. On macOS every system
/// library and framework is in the dyld shared cache, under the baseline's
/// `/usr/lib` and `/System/Library` read grants, so nothing is added; a
/// library elsewhere (a package manager's prefix) is refused by name rather
/// than granted. On Linux, the qualified loader and libc family.
pub(crate) fn installer_libraries(
    provider: &str,
    binary: &Path,
) -> Result<Vec<String>, ProviderError> {
    if cfg!(target_os = "macos") {
        for needed in header_dependencies(provider, binary)? {
            if !(needed.starts_with("/usr/lib/") || needed.starts_with("/System/Library/")) {
                return Err(fail(
                    provider,
                    format!(
                        "{} needs {needed}, outside the system libraries the confined \
                     installer may load",
                        binary.display()
                    ),
                ));
            }
        }
        return Ok(Vec::new());
    }
    library_grants(provider, &[], vec![binary.to_path_buf()])
}

/// The host libraries `queue`'s binaries load, transitively, from the
/// qualified set; a dependency one of `installed` satisfies is followed
/// instead. Anything else is refused by name.
pub(crate) fn library_grants(
    provider: &str,
    installed: &[PathBuf],
    mut queue: Vec<PathBuf>,
) -> Result<Vec<String>, ProviderError> {
    let mut grants: Vec<String> = Vec::new();
    let mut visited = std::collections::BTreeSet::new();
    while let Some(binary) = queue.pop() {
        if !visited.insert(binary.clone()) {
            continue;
        }
        for needed in header_dependencies(provider, &binary)? {
            let basename = Path::new(&needed)
                .file_name()
                .and_then(|p| p.to_str())
                .ok_or_else(|| {
                    fail(
                        provider,
                        format!("{}: invalid dependency {needed}", binary.display()),
                    )
                })?;
            let local: Vec<_> = installed
                .iter()
                .filter(|p| p.file_name().is_some_and(|s| s == basename))
                .collect();
            if local.len() == 1 {
                queue.push(local[0].to_path_buf());
                continue;
            }
            #[cfg(target_os = "macos")]
            {
                if [
                    "/usr/lib/libSystem.B.dylib",
                    "/usr/lib/libc++.1.dylib",
                    "/usr/lib/libresolv.9.dylib",
                    "/System/Library/Frameworks/CoreFoundation.framework/Versions/A/CoreFoundation",
                    "/System/Library/Frameworks/Security.framework/Versions/A/Security",
                ]
                .contains(&needed.as_str())
                {
                    // These OS libraries live in the dyld cache, not necessarily
                    // as separate files. The baseline already exposes that cache.
                    grants.push(if needed.starts_with("/usr/lib/") {
                        "/usr/lib".into()
                    } else {
                        needed.split("/Versions/").next().unwrap().into()
                    });
                    continue;
                }
            }
            #[cfg(target_os = "linux")]
            {
                let allowed = [
                    "ld-linux-aarch64.so.1",
                    "libc.so.6",
                    "libm.so.6",
                    "libdl.so.2",
                    "libpthread.so.0",
                    "libstdc++.so.6",
                    "libgcc_s.so.1",
                    "librt.so.1",
                ];
                if allowed.contains(&basename) {
                    let candidate = if needed.starts_with('/') {
                        PathBuf::from(&needed)
                    } else {
                        [
                            "/lib/aarch64-linux-gnu",
                            "/usr/lib/aarch64-linux-gnu",
                            "/lib",
                        ]
                        .iter()
                        .map(|p| Path::new(p).join(&needed))
                        .find(|p| p.is_file())
                        .unwrap_or_default()
                    };
                    if let Ok(real) = candidate.canonicalize() {
                        grants.push(real.to_string_lossy().into_owned());
                        queue.push(real);
                        continue;
                    }
                }
            }
            return Err(fail(
                provider,
                format!("{} needs unqualified library {needed}", binary.display()),
            ));
        }
    }
    Ok(grants)
}

pub(crate) fn header_dependencies(
    provider: &str,
    path: &Path,
) -> Result<Vec<String>, ProviderError> {
    use object::read::elf::{Dyn, ProgramHeader};
    let data =
        std::fs::read(path).map_err(|e| fail(provider, format!("{}: {e}", path.display())))?;
    let error = |e: object::Error| fail(provider, format!("{}: {e}", path.display()));
    let utf8 = |b: &[u8]| String::from_utf8(b.to_vec()).map_err(|e| fail(provider, e));
    let mut out = vec![];
    if data.starts_with(b"\x7fELF") {
        let elf = object::read::elf::ElfFile64::<object::Endianness>::parse(data.as_slice())
            .map_err(error)?;
        let endian = elf.endian();
        let table = elf.elf_section_table();
        let dynamic = table.dynamic(endian, data.as_slice()).map_err(error)?;
        for header in elf.elf_program_headers() {
            if let Some(interpreter) = header.interpreter(endian, data.as_slice()).map_err(error)? {
                out.push(utf8(interpreter)?);
            }
            if header.p_type(endian) == object::elf::PT_DYNAMIC && dynamic.is_none() {
                return Err(fail(
                    provider,
                    format!(
                        "{}: dynamic ELF without section metadata is unqualified",
                        path.display()
                    ),
                ));
            }
        }
        if let Some((entries, index)) = dynamic {
            let strings = table
                .strings(endian, data.as_slice(), index)
                .map_err(error)?;
            for entry in entries {
                if entry.tag32(endian) == Some(object::elf::DT_NEEDED) {
                    out.push(utf8(entry.string(endian, strings).map_err(error)?)?);
                }
            }
        }
    } else if data.starts_with(b"\xcf\xfa\xed\xfe") {
        let macho = object::read::macho::MachOFile64::<object::Endianness>::parse(data.as_slice())
            .map_err(error)?;
        let mut commands = macho.macho_load_commands().map_err(error)?;
        while let Some(command) = commands.next().map_err(error)? {
            // LC_ID_DYLIB names the file itself, not a dependency.
            if command.cmd() == object::macho::LC_ID_DYLIB {
                continue;
            }
            if let Some(dylib) = command.dylib().map_err(error)? {
                out.push(utf8(
                    command
                        .string(macho.endian(), dylib.dylib.name)
                        .map_err(error)?,
                )?);
            }
        }
    } else if data.starts_with(b"\xca\xfe\xba\xbe") || data.starts_with(b"\xfe\xed\xfa") {
        return Err(fail(
            provider,
            format!("{}: binary format is not qualified", path.display()),
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_reads_the_first_numeric_word() {
        assert_eq!(release("t", "pixi 0.84.2\n").unwrap(), (0, 84, 2));
        assert_eq!(
            release("t", "2026.11.9 macos-arm64 (2026-11-01)").unwrap(),
            (2026, 11, 9)
        );
        assert_eq!(release("t", "v1.2.3").unwrap(), (1, 2, 3));
        assert!(release("t", "pixi dev").is_err());
    }

    #[test]
    fn the_sweep_keeps_referenced_objects_only() {
        let dir = std::env::temp_dir().join(format!(
            "devcroft-artifacts-sweep-{}-{:x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let store = dir.join("store");
        let kept = "a".repeat(64);
        let gone = "b".repeat(64);
        let half = "c".repeat(64);
        for id in [&kept, &gone, &half] {
            std::fs::create_dir_all(store.join(id).join("data")).unwrap();
            std::fs::write(store.join(format!(".{id}.lock")), "").unwrap();
        }
        std::fs::write(store.join(&kept).join("complete.sha256"), "x").unwrap();
        std::fs::write(store.join(&gone).join("complete.sha256"), "x").unwrap();
        std::fs::create_dir(store.join(".version")).unwrap();
        std::fs::write(store.join(".store.lock"), "").unwrap();
        let refs = BTreeSet::from([kept.clone()]);
        sweep_unreferenced("t", &store, &refs).unwrap();
        assert!(store.join(&kept).is_dir());
        assert!(store.join(format!(".{kept}.lock")).exists());
        for id in [&gone, &half] {
            assert!(!store.join(id).exists());
            assert!(!store.join(format!(".{id}.lock")).exists());
        }
        assert!(store.join(".version").is_dir());
        assert!(store.join(".store.lock").exists());
        sweep_unreferenced("t", &store, &Default::default()).unwrap();
        assert!(!store.join(&kept).exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Concurrent `up` and sweep: the sweep's exclusive store lock waits for
    /// every `up` lease, so an object acquired but not yet recorded in `Meta`
    /// cannot be removed under it. Two leases do not exclude each other.
    #[test]
    fn a_sweep_waits_for_every_up_lease() {
        let dir = std::env::temp_dir().join(format!(
            "devcroft-artifacts-lock-{}-{:x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let path = dir.join(".store.lock");
        let first = lock(&path, false).unwrap();
        let second = lock(&path, false).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let sweeper = {
            let path = path.clone();
            std::thread::spawn(move || {
                let _exclusive = lock(&path, true).unwrap();
                tx.send(()).unwrap();
            })
        };
        let wait = std::time::Duration::from_millis(200);
        assert!(rx.recv_timeout(wait).is_err(), "sweep ran under two leases");
        drop(first);
        assert!(rx.recv_timeout(wait).is_err(), "sweep ran under one lease");
        drop(second);
        rx.recv_timeout(std::time::Duration::from_secs(5))
            .expect("sweep never ran after the leases ended");
        sweeper.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn digest_frames_files_and_refuses_escaping_symlinks() {
        let dir = std::env::temp_dir().join(format!(
            "devcroft-artifacts-digest-{}-{:x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let dir = dir.canonicalize().unwrap();
        std::fs::write(dir.join("a"), "bc").unwrap();
        let before = installed_digest("t", &dir).unwrap();
        std::fs::remove_file(dir.join("a")).unwrap();
        std::fs::write(dir.join("ab"), "c").unwrap();
        assert_ne!(before, installed_digest("t", &dir).unwrap());
        std::os::unix::fs::symlink("/bin/sh", dir.join("escaped")).unwrap();
        assert!(
            installed_digest("t", &dir)
                .unwrap_err()
                .to_string()
                .contains("escapes")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A fresh object with `content/bin/tool` and a staged input, under a
    /// scratch store.
    struct Built {
        dir: PathBuf,
        object: PathBuf,
        content: PathBuf,
        input: PathBuf,
    }
    impl Drop for Built {
        fn drop(&mut self) {
            let _ = remove_object(&self.dir);
        }
    }
    fn built() -> Built {
        let dir = std::env::temp_dir().join(format!(
            "devcroft-seal-{}-{:x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let object = dir.join("store").join("a".repeat(64));
        let content = object.join("prefix");
        std::fs::create_dir_all(content.join("bin")).unwrap();
        std::fs::write(content.join("bin/tool"), "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(
            content.join("bin/tool"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        std::os::unix::fs::symlink("tool", content.join("bin/alias")).unwrap();
        let input = object.join("pixi.lock");
        std::fs::write(&input, "locked").unwrap();
        let dir = dir.canonicalize().unwrap();
        let object = dir.join("store").join("a".repeat(64));
        Built {
            content: object.join("prefix"),
            input: object.join("pixi.lock"),
            object,
            dir,
        }
    }
    fn applied() -> crate::policy::CompiledPolicy {
        let (manifest, _) = crate::config::parse("[sandbox]\nname = \"t\"\n").unwrap();
        crate::policy::compile(&manifest)
    }

    fn seal_it(b: &Built) -> Result<String, ProviderError> {
        let lock = lock(&b.dir.join(".obj.lock"), true).unwrap();
        seal(
            &Seal {
                provider: "t",
                object: &b.object,
                content: &b.content,
                inputs: &[(b.input.clone(), b"locked".as_slice())],
                policy: &applied(),
            },
            &lock,
        )
    }
    fn refused(b: &Built, needle: &str) {
        let err = seal_it(b).unwrap_err().to_string();
        assert!(err.contains(needle), "{err}");
        assert!(err.contains("no object was published"), "{err}");
        assert!(!b.object.join(RECEIPT).exists());
        assert!(!b.object.join(POLICY_RECORD).exists());
    }

    #[test]
    fn a_clean_object_is_published_read_only_and_can_still_be_removed() {
        let b = built();
        let digest = seal_it(&b).unwrap();
        assert_eq!(
            std::fs::read_to_string(b.object.join(RECEIPT)).unwrap(),
            digest
        );
        assert_eq!(installed_digest("t", &b.content).unwrap(), digest);
        for path in [
            b.content.clone(),
            b.content.join("bin"),
            b.content.join("bin/tool"),
        ] {
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o222, 0, "{} is writable", path.display());
        }
        assert!(std::fs::write(b.content.join("bin/new"), "x").is_err());
        // The policy the installer ran under is recorded with it.
        let recorded: crate::policy::CompiledPolicy =
            serde_json::from_slice(&std::fs::read(b.object.join(POLICY_RECORD)).unwrap()).unwrap();
        assert_eq!(recorded, applied());
        // The sweep removes it like any unreferenced object.
        sweep_unreferenced("t", &b.dir.join("store"), &BTreeSet::new()).unwrap();
        assert!(!b.object.exists());
    }

    #[test]
    fn an_escaping_or_dangling_symlink_is_never_published() {
        let b = built();
        std::os::unix::fs::symlink("/bin/sh", b.content.join("bin/escape")).unwrap();
        refused(&b, "resolving outside its object");
        let b = built();
        std::os::unix::fs::symlink("../../pixi.lock", b.content.join("bin/lock")).unwrap();
        refused(&b, "resolving outside its object");
        let b = built();
        std::os::unix::fs::symlink("missing", b.content.join("bin/dangling")).unwrap();
        refused(&b, "resolves to nothing");
    }

    #[test]
    fn setuid_setgid_and_special_files_are_never_published() {
        for mode in [0o4755, 0o2755] {
            let b = built();
            std::fs::set_permissions(
                b.content.join("bin/tool"),
                std::fs::Permissions::from_mode(mode),
            )
            .unwrap();
            refused(&b, "setuid or setgid");
        }
        let b = built();
        let fifo =
            std::ffi::CString::new(b.content.join("bin/pipe").as_os_str().as_encoded_bytes())
                .unwrap();
        // SAFETY: a NUL-terminated path this test owns.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o644) }, 0);
        refused(&b, "device, FIFO or socket");
    }

    #[test]
    fn a_hard_link_is_published_only_when_every_link_is_inside_the_object() {
        // Control: a package cache inside the object, linked into the prefix.
        let b = built();
        std::fs::create_dir_all(b.object.join("cache")).unwrap();
        std::fs::write(b.object.join("cache/lib"), "shared").unwrap();
        std::fs::hard_link(b.object.join("cache/lib"), b.content.join("lib")).unwrap();
        seal_it(&b).unwrap();

        let b = built();
        std::fs::write(b.dir.join("outside"), "host").unwrap();
        std::fs::hard_link(b.dir.join("outside"), b.content.join("lib")).unwrap();
        refused(&b, "hard-linked to a file outside its object");
    }

    #[test]
    fn a_changed_input_is_never_published() {
        let b = built();
        std::fs::write(&b.input, "rewritten").unwrap();
        refused(&b, "changed its input");
    }
}
