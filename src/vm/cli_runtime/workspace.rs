//! The host directories a guest shares, as a native sandbox has them, and the
//! paths in them the helper refuses.

use super::*;

/// The directories a native sandbox of this project writes, created as native
/// `up` creates them: the project root, `<project>/.devcroft/<name>/home`, and
/// the sandbox's own scratch directory under `/private/tmp/dc-<uid>`.
pub fn native_share_set(
    sandbox_name: &str,
    project_root: &Path,
    state_root: &Path,
) -> Result<Vec<HelperShare>, VmCliError> {
    let workspace =
        fs::canonicalize(project_root).map_err(|e| VmCliError::StateIo(e.to_string()))?;
    let home = crate::services::artifact_dir(&workspace, sandbox_name).join("home");
    fs::create_dir_all(&home)
        .map_err(|e| VmCliError::StateIo(format!("{}: {e}", home.display())))?;
    let home = fs::canonicalize(&home).map_err(|e| VmCliError::StateIo(e.to_string()))?;
    let temp = crate::runtime::local_temp::start(state_root)
        .map_err(|e| VmCliError::StateIo(format!("sandbox scratch directory: {e}")))?;
    let temp = fs::canonicalize(&temp).map_err(|e| VmCliError::StateIo(e.to_string()))?;
    Ok(vec![
        HelperShare {
            role: ShareRole::Workspace,
            host_path: workspace,
        },
        HelperShare {
            role: ShareRole::Home,
            host_path: home,
        },
        HelperShare {
            role: ShareRole::Temp,
            host_path: temp,
        },
    ])
}

/// What a native sandbox of this checkout keeps from its workload, for the
/// project share: `devcroft.toml` and the checkout identity are hidden, and
/// an untrusted checkout's Git state that the host would execute is read-only
/// (`add-manifest-approval` D9 and D11). `create` makes a missing
/// `.git/hooks/`, as native `up` does; commands that only describe pass false.
pub fn vm_protections(
    project_root: &Path,
    trusted: bool,
    create: bool,
) -> Result<Vec<HelperProtection>, VmCliError> {
    let root = fs::canonicalize(project_root).map_err(|e| VmCliError::StateIo(e.to_string()))?;
    let mut out: Vec<HelperProtection> = crate::trust::manifest_protected_paths(&root)
        .into_iter()
        .map(|path| HelperProtection {
            path,
            access: ProtectedAccess::None,
        })
        .collect();
    if !trusted {
        let git = if create {
            crate::trust::collect_untrusted_git_protections(&root)
        } else {
            crate::trust::preview_untrusted_git_protections(&root)
        }
        .map_err(|e| VmCliError::layered(ErrorLayer::Config, e))?;
        out.extend(git.into_iter().map(|p| HelperProtection {
            path: p.path,
            access: ProtectedAccess::ReadOnly,
        }));
    }
    Ok(out)
}

/// The protections of an existing instance as it recorded them, else those
/// `up --runtime vm` would apply.
pub fn expected_protections(
    sandbox_name: &str,
    project_root: &Path,
    trusted: bool,
) -> Result<Vec<HelperProtection>, VmCliError> {
    match load_vm_instance(sandbox_name)? {
        Some(inst) => Ok(inst.meta.protect),
        None => vm_protections(project_root, trusted, false),
    }
}

/// Maps a host working directory into the canonical guest workspace (`/workspace`).
/// The guest directory a session starts in. With shares, a directory inside one
/// of them is the same path in the guest, as native starts in the host working
/// directory; anything else starts at the project root.
pub fn map_guest_cwd(meta: &VmCliMetadata, host_cwd: &Path) -> String {
    if meta.shares.is_empty() {
        return CANONICAL_GUEST_WORKSPACE.to_string();
    }
    let cwd = fs::canonicalize(host_cwd).unwrap_or_else(|_| host_cwd.to_path_buf());
    if meta.shares.iter().any(|s| cwd.starts_with(&s.host_path)) {
        return cwd.to_string_lossy().into_owned();
    }
    meta.shares
        .iter()
        .find(|s| s.role == ShareRole::Workspace)
        .map(|s| s.host_path.to_string_lossy().into_owned())
        .unwrap_or_else(|| CANONICAL_GUEST_WORKSPACE.to_string())
}

/// The host directories a VM instance of this project shares, without
/// creating anything: the recorded set for an existing instance, else the
/// paths `up --runtime vm` would share.
pub fn expected_share_paths(sandbox_name: &str, project_root: &Path) -> Vec<HelperShare> {
    if let Ok(Some(inst)) = load_vm_instance(sandbox_name)
        && !inst.meta.shares.is_empty()
    {
        return inst.meta.shares;
    }
    let workspace = fs::canonicalize(project_root).unwrap_or_else(|_| project_root.to_path_buf());
    let home = crate::services::artifact_dir(&workspace, sandbox_name).join("home");
    let mut shares = vec![
        HelperShare {
            role: ShareRole::Workspace,
            host_path: workspace,
        },
        HelperShare {
            role: ShareRole::Home,
            host_path: home,
        },
    ];
    if let Ok(paths) = StatePaths::new(sandbox_name) {
        shares.push(HelperShare {
            role: ShareRole::Temp,
            host_path: crate::runtime::local_temp::path(&paths.root),
        });
    }
    shares
}
