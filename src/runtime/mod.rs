//! The base runtime namespace: the shell and userland a sandbox can run,
//! by name and by absolute path (`add-runtime-provenance`).
//!
//! devcroft does not ship a runtime of its own yet. What this module owns
//! today is the **definition** of the namespace — which names count as
//! shell and userland, and which absolute paths each is looked up at — and
//! the **record** of where each one resolves in a given sandbox
//! ([`provenance`]). The record is what makes the owner's invariant
//! testable: every shell or utility a sandbox can execute comes from a
//! pinned source (the provider's lock, or later a devcroft runtime the
//! project pins), never from the host, except named exceptions.
//!
//! `docs/base-runtime.md` publishes the same list.

pub mod applets;
pub mod layer;
pub mod local_temp;
pub mod namespace;
pub mod owned_dir;
pub mod provenance;
pub mod redirect;
pub mod sh;

/// The runtime target triple this binary was built for (`pin-runtime-artifact-binary`).
pub const HOST_TARGET: &str = env!("DEVCROFT_TARGET");

/// Descriptor of an immutable, content-addressed runtime artifact object
/// (`pin-runtime-artifact-binary`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimePlan {
    /// Embedded runtime generation.
    pub generation: u32,
    /// Target triple for the runtime binary.
    pub target: String,
    /// Content-addressed 64-hex object ID under `~/.local/share/devcroft-artifacts/runtime/`.
    pub object_id: String,
    /// Root directory of the runtime object (`~/.local/share/devcroft-artifacts/runtime/<id>`).
    pub object_dir: std::path::PathBuf,
    /// Immutable runtime binary path (`<object_dir>/data/devcroft`).
    pub binary: std::path::PathBuf,
    /// Immutable macOS exec-redirect library (`<object_dir>/data/libdevcroft-redirect.dylib`).
    pub redirect_lib: Option<std::path::PathBuf>,
    /// Minimal host loader/libc paths required by [`RuntimePlan::binary`].
    pub host_libraries: Vec<String>,
}

const RUNTIME_DATA_DIR: &str = "data";
const RUNTIME_BIN_NAME: &str = "devcroft";

fn runtime_err(msg: impl std::fmt::Display) -> crate::provider::ProviderError {
    crate::provider::ProviderError::ResolutionFailed(format!(
        "{}: {msg}",
        crate::provider::artifacts::RUNTIME_STORE
    ))
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn runtime_object_id(exe_bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    let frame = |h: &mut Sha256, part: &[u8]| {
        h.update((part.len() as u64).to_be_bytes());
        h.update(part);
    };
    frame(&mut h, b"runtime-v1");
    frame(&mut h, &GENERATION.to_be_bytes());
    frame(&mut h, HOST_TARGET.as_bytes());
    frame(&mut h, sha256_hex(exe_bytes).as_bytes());
    if redirect::available() {
        frame(&mut h, sha256_hex(redirect::LIBRARY).as_bytes());
    } else {
        frame(&mut h, b"");
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn verify_object_dir(
    id: &str,
    object_dir: &std::path::Path,
) -> Result<Option<RuntimePlan>, crate::provider::ProviderError> {
    use crate::provider::artifacts;
    let receipt = object_dir.join(artifacts::RECEIPT);
    let data_dir = object_dir.join(RUNTIME_DATA_DIR);
    let binary = data_dir.join(RUNTIME_BIN_NAME);
    let redirect_lib = redirect::available().then(|| data_dir.join(redirect::FILE_NAME));
    if !receipt.is_file()
        || !binary.is_file()
        || redirect_lib.as_ref().is_some_and(|p| !p.is_file())
    {
        return Ok(None);
    }
    let expected = match std::fs::read_to_string(&receipt) {
        Ok(text) => text,
        Err(_) => return Ok(None),
    };
    let actual = artifacts::installed_digest(artifacts::RUNTIME_STORE, &data_dir)?;
    if expected.trim() != actual {
        return Ok(None);
    }
    let host_libraries = artifacts::installer_libraries(artifacts::RUNTIME_STORE, &binary)?;
    Ok(Some(RuntimePlan {
        generation: GENERATION,
        target: HOST_TARGET.to_owned(),
        object_id: id.to_owned(),
        object_dir: object_dir.to_path_buf(),
        binary,
        redirect_lib,
        host_libraries,
    }))
}

/// Materialize the embedded runtime binary (and macOS redirect library when
/// available) into `~/.local/share/devcroft-artifacts/runtime/<id>/`.
pub fn materialize_object(
    exe: &std::path::Path,
) -> Result<RuntimePlan, crate::provider::ProviderError> {
    let store = crate::provider::artifacts::root(crate::provider::artifacts::RUNTIME_STORE)?;
    materialize_object_in(&store, exe)
}

/// Reuse an existing, verified immutable runtime object by `object_id`.
pub fn load_existing_object(
    object_id: &str,
) -> Result<Option<RuntimePlan>, crate::provider::ProviderError> {
    let store = crate::provider::artifacts::root(crate::provider::artifacts::RUNTIME_STORE)?;
    load_existing_object_in(&store, object_id)
}

pub(crate) fn load_existing_object_in(
    store: &std::path::Path,
    object_id: &str,
) -> Result<Option<RuntimePlan>, crate::provider::ProviderError> {
    use crate::provider::artifacts;
    if !artifacts::is_object_id(object_id) {
        return Ok(None);
    }
    let object_dir = store.join(object_id);
    if !object_dir.exists() {
        return Ok(None);
    }
    let _lock = artifacts::lock(&store.join(format!(".{object_id}.lock")), false)?;
    verify_object_dir(object_id, &object_dir)
}

pub(crate) fn materialize_object_in(
    store: &std::path::Path,
    exe: &std::path::Path,
) -> Result<RuntimePlan, crate::provider::ProviderError> {
    use crate::provider::artifacts;
    use std::os::unix::fs::PermissionsExt;

    let exe_bytes =
        std::fs::read(exe).map_err(|e| runtime_err(format!("{}: {e}", exe.display())))?;
    let object_id = runtime_object_id(&exe_bytes);
    std::fs::create_dir_all(store).map_err(|e| runtime_err(format!("{}: {e}", store.display())))?;
    let _lock = artifacts::lock(&store.join(format!(".{object_id}.lock")), true)?;
    let object_dir = store.join(&object_id);
    if let Some(plan) = verify_object_dir(&object_id, &object_dir)? {
        return Ok(plan);
    }

    artifacts::remove_object(&object_dir)
        .map_err(|e| runtime_err(format!("{}: {e}", object_dir.display())))?;
    let data_dir = object_dir.join(RUNTIME_DATA_DIR);
    std::fs::create_dir_all(&data_dir)
        .map_err(|e| runtime_err(format!("{}: {e}", data_dir.display())))?;
    let binary = data_dir.join(RUNTIME_BIN_NAME);
    std::fs::write(&binary, &exe_bytes)
        .map_err(|e| runtime_err(format!("{}: {e}", binary.display())))?;
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755))
        .map_err(|e| runtime_err(format!("{}: {e}", binary.display())))?;
    let redirect_lib = redirect::available().then(|| data_dir.join(redirect::FILE_NAME));
    if let Some(ref lib_path) = redirect_lib {
        std::fs::write(lib_path, redirect::LIBRARY)
            .map_err(|e| runtime_err(format!("{}: {e}", lib_path.display())))?;
        std::fs::set_permissions(lib_path, std::fs::Permissions::from_mode(0o644))
            .map_err(|e| runtime_err(format!("{}: {e}", lib_path.display())))?;
    }
    let host_libraries = artifacts::installer_libraries(artifacts::RUNTIME_STORE, &binary)?;
    artifacts::read_only(&data_dir)
        .map_err(|e| runtime_err(format!("{}: {e}", data_dir.display())))?;
    let digest = artifacts::installed_digest(artifacts::RUNTIME_STORE, &data_dir)?;
    let pending = object_dir.join("complete.pending");
    let receipt = object_dir.join(artifacts::RECEIPT);
    std::fs::write(&pending, &digest)
        .and_then(|()| std::fs::rename(&pending, &receipt))
        .map_err(|e| runtime_err(format!("{}: {e}", receipt.display())))?;
    Ok(RuntimePlan {
        generation: GENERATION,
        target: HOST_TARGET.to_owned(),
        object_id,
        object_dir,
        binary,
        redirect_lib,
        host_libraries,
    })
}

/// The runtime generation this binary embeds (`add-own-userland` D2).
///
/// It identifies the runtime's *behaviour* — the applet inventory and
/// its upstream versions ([`applets::VERSION`] and the userland crate
/// versions), the shell's ([`sh::VERSION`]), the absolute-path mapping
/// rules, and anything later added to the runtime — not the devcroft
/// release. A project pins it with `[runtime] generation`, and a binary
/// whose generation differs refuses that project at `up`.
pub const GENERATION: u32 = 5;

/// The runtime directory's name under a sandbox's artifact directory
/// (`<project>/.devcroft/<name>/runtime/`).
pub const DIR: &str = "runtime";

/// Write the runtime directory: one link per applet and one for the shell, named after it, to
/// `exe` (devcroft's own binary), which dispatches on that name
/// ([`applets::dispatch_argv0`]). Idempotent: a correct link is left alone,
/// a wrong one replaced, and an entry that is no applet of this generation
/// removed, so the directory always holds exactly this generation.
///
/// The links name `exe` directly rather than the `EXE_LINK` beside the
/// directory: that link sits in the artifact directory, which a view
/// contains only when the manifest grants the project root, and the
/// runtime must not depend on that grant.
pub fn materialize(artifact_dir: &std::path::Path, exe: &std::path::Path) -> std::io::Result<()> {
    let links: Vec<_> = applets::INVENTORY
        .iter()
        .map(|a| a.name)
        .chain([sh::NAME])
        // The brew applet (`add-brew-package-layer`), research builds only.
        // Not a new generation until the gate is removed (task 8.2).
        .chain(cfg!(feature = "research-brew").then_some("brew"))
        .map(|name| (name.to_owned(), exe.to_path_buf()))
        .collect();
    owned_dir::sync_links(artifact_dir, DIR, &links)
}

/// Revision of [`BASE_NAMES`]. Bumped whenever the list changes, so a
/// record written under an older list is recognisable as such.
pub const BASE_NAMES_REVISION: u32 = 2;

/// The base names: the POSIX shell, the coreutils floor measured for
/// `add-own-userland`, the extension applets (`add-runtime-coreutils-extension`),
/// and the userland families an environment commonly supplies and scripts call
/// by absolute path.
///
/// Deliberately about *userland*, not about what a runtime ships: a name a
/// future devcroft runtime lacks still belongs here when environments
/// supply it, because a script calling `/bin/awk` is asking the same
/// question either way.
pub const BASE_NAMES: &[&str] = &[
    "sh",
    "env", // the two every script needs by absolute path
    // coreutils floor
    "ls",
    "cat",
    "cp",
    "mv",
    "rm",
    "mkdir",
    "rmdir",
    "ln",
    "touch",
    "head",
    "tail",
    "wc",
    "sort",
    "uniq",
    "cut",
    "tr",
    "echo",
    "printf",
    "test",
    "pwd",
    "true",
    "false",
    "seq",
    "basename",
    "dirname",
    "readlink",
    "realpath",
    "stat",
    "chmod",
    "mktemp",
    "tee",
    "date",
    "id",
    "uname",
    "hostname",
    "yes",
    "sleep",
    "nohup",
    // coreutils extension (17 admitted; `timeout` rejected in Task 3.1)
    "expr",
    "nproc",
    "base64",
    "od",
    "du",
    "install",
    "paste",
    "comm",
    "fold",
    "dd",
    "truncate",
    "printenv",
    "whoami",
    "kill",
    "sha256sum",
    "md5sum",
    "cksum",
    // userland families environments commonly supply
    "grep",
    "sed",
    "awk",
    "find",
    "xargs",
    "diff",
    "tar",
    "gzip",
];

/// The absolute paths `name` is looked up at, in the order a script is
/// likely to use them.
pub fn absolute_paths(name: &str) -> Vec<String> {
    match name {
        "sh" => vec!["/bin/sh".to_owned()],
        "env" => vec!["/usr/bin/env".to_owned()],
        other => vec![format!("/bin/{other}"), format!("/usr/bin/{other}")],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn materialize_writes_exactly_this_generations_links() {
        let top = std::env::temp_dir().join(format!("dc-rtdir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&top);
        let artifacts = top.join(".devcroft/n");
        let dir = artifacts.join(DIR);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("stale"), "").unwrap();
        std::os::unix::fs::symlink("/elsewhere", dir.join("ls")).unwrap();
        let exe = std::path::Path::new("/opt/devcroft/bin/devcroft");
        materialize(&artifacts, exe).unwrap();
        materialize(&artifacts, exe).unwrap();
        let mut names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        let mut expected: Vec<String> = applets::INVENTORY
            .iter()
            .map(|a| a.name.to_owned())
            .chain([sh::NAME.to_owned()])
            .collect();
        expected.sort();
        assert_eq!(names, expected);
        assert_eq!(std::fs::read_link(dir.join("ls")).unwrap(), exe);
        let _ = std::fs::remove_dir_all(&top);
    }

    #[test]
    fn base_names_are_unique() {
        let mut seen = std::collections::BTreeSet::new();
        for n in BASE_NAMES {
            assert!(seen.insert(*n), "{n} listed twice");
        }
    }

    #[test]
    fn sh_and_env_have_their_conventional_paths() {
        assert_eq!(absolute_paths("sh"), ["/bin/sh"]);
        assert_eq!(absolute_paths("env"), ["/usr/bin/env"]);
        assert_eq!(absolute_paths("ls"), ["/bin/ls", "/usr/bin/ls"]);
    }

    #[test]
    fn runtime_object_materializes_reuses_and_repairs_tampered_content() {
        use std::os::unix::fs::PermissionsExt;
        let exe = std::env::current_exe().unwrap();
        let top = std::env::temp_dir().join(format!(
            "dc-rtobj-{}-{:x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let store = top.join("runtime");
        let first = materialize_object_in(&store, &exe).unwrap();
        assert_eq!(first.generation, GENERATION);
        assert_eq!(first.target, HOST_TARGET);
        assert!(first.binary.is_file());
        assert!(
            first
                .object_dir
                .join(crate::provider::artifacts::RECEIPT)
                .is_file()
        );
        let mode = std::fs::metadata(&first.binary)
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o222, 0, "runtime object binary must be read-only");
        assert_ne!(
            mode & 0o111,
            0,
            "runtime object binary must remain executable"
        );

        let reused = load_existing_object_in(&store, &first.object_id)
            .unwrap()
            .expect("existing verified object");
        assert_eq!(reused, first);
        let second = materialize_object_in(&store, &exe).unwrap();
        assert_eq!(second, first);

        // Tampering with the receipt forces a clean repair on the next materialization.
        let receipt = first.object_dir.join(crate::provider::artifacts::RECEIPT);
        std::fs::write(&receipt, "0".repeat(64)).unwrap();
        assert!(
            load_existing_object_in(&store, &first.object_id)
                .unwrap()
                .is_none()
        );
        let repaired = materialize_object_in(&store, &exe).unwrap();
        assert_eq!(repaired, first);

        // A different binary produces a distinct object ID.
        let other_bin = top.join("other-devcroft");
        let mut bytes = std::fs::read(&exe).unwrap();
        bytes.push(0);
        std::fs::write(&other_bin, bytes).unwrap();
        let other_id = runtime_object_id(&std::fs::read(&other_bin).unwrap());
        assert_ne!(other_id, first.object_id);

        let _ = crate::provider::artifacts::remove_object(&first.object_dir);
        let _ = std::fs::remove_dir_all(&top);
    }
}
