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
mod names;
pub mod namespace;
pub mod owned_dir;
pub mod provenance;
pub mod redirect;
pub mod sh;
mod targets;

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
        .map(|name| (name.to_owned(), exe.to_path_buf()))
        .collect();
    owned_dir::sync_links(artifact_dir, DIR, &links)
}

pub use names::*;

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
}
