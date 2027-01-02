//! The local artifact bundle a VM boots from.

use super::*;

/// Resolves `(manifest_file, trusted_root)` from `--vm-manifest`,
/// `DEVCROFT_VM_MANIFEST`, or `~/.local/share/devcroft/vm-artifacts/manifest.json`.
pub fn resolve_vm_manifest_path(flag: Option<&Path>) -> Result<(PathBuf, PathBuf), VmCliError> {
    let raw = if let Some(p) = flag {
        p.to_path_buf()
    } else if let Some(env_p) = std::env::var_os("DEVCROFT_VM_MANIFEST").filter(|v| !v.is_empty()) {
        PathBuf::from(env_p)
    } else {
        data_dir()?.join("vm-artifacts").join("manifest.json")
    };

    let cwd = std::env::current_dir().map_err(|e| VmCliError::StateIo(e.to_string()))?;
    let abs = if raw.is_absolute() {
        raw
    } else {
        cwd.join(raw)
    };
    let manifest_file = if abs.is_dir() {
        abs.join("manifest.json")
    } else {
        abs
    };
    if !manifest_file.is_file() {
        return Err(VmCliError::layered(
            ErrorLayer::Backend,
            format!(
                "trusted VM artifact manifest {} not found; pass `--vm-manifest <path>` or set DEVCROFT_VM_MANIFEST",
                manifest_file.display()
            ),
        ));
    }
    let trusted_root = manifest_file
        .parent()
        .ok_or_else(|| {
            VmCliError::layered(ErrorLayer::Config, "VM manifest path has no parent dir")
        })?
        .to_path_buf();
    Ok((manifest_file, trusted_root))
}

pub(crate) fn verify_artifact_file(
    label: &str,
    path: &Path,
    expected_sha256: &str,
) -> Result<(PathBuf, String), VmCliError> {
    if !path.is_file() {
        return Err(VmCliError::layered(
            ErrorLayer::Backend,
            format!("trusted VM {label} artifact {} not found", path.display()),
        ));
    }
    let canonical = fs::canonicalize(path).map_err(|e| {
        VmCliError::layered(ErrorLayer::Backend, format!("{}: {e}", path.display()))
    })?;
    let actual = sha256_file_hex(&canonical).map_err(|e| {
        VmCliError::layered(ErrorLayer::Backend, format!("{}: {e}", canonical.display()))
    })?;
    if actual != expected_sha256.to_ascii_lowercase() {
        return Err(VmCliError::layered(
            ErrorLayer::Backend,
            format!(
                "trusted VM {label} artifact {} SHA-256 mismatch (expected {}, got {actual})",
                canonical.display(),
                expected_sha256
            ),
        ));
    }
    Ok((canonical, actual))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallLocalVmBundleRequest {
    pub helper: PathBuf,
    pub kernel: PathBuf,
    pub initramfs: PathBuf,
    pub runtime_image: PathBuf,
    pub workload: Option<PathBuf>,
    pub data_seed: Option<PathBuf>,
    /// The preparation image (pinned Nix bootstrap and CA bundle); a
    /// placeholder when absent, which leaves VM preparation unavailable.
    pub preparation_image: Option<PathBuf>,
    /// The empty ext4 filesystem a project's Nix store is prepared into.
    pub store_seed: Option<PathBuf>,
    pub version: String,
    pub out_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledVmBundleSummary {
    pub manifest_path: PathBuf,
    pub bundle_dir: PathBuf,
    pub manifest_version: String,
    pub target: GuestTarget,
    pub has_workload: bool,
}

pub(super) fn validate_bundle_version(version: &str) -> Result<(), VmCliError> {
    if version.is_empty()
        || version.len() > 64
        || version == "."
        || version == ".."
        || !version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err(VmCliError::layered(
            ErrorLayer::Config,
            format!(
                "invalid VM bundle version `{version}` (expected 1..=64 ASCII alphanumeric/._- characters)"
            ),
        ));
    }
    Ok(())
}

pub(crate) fn copy_regular_artifact(
    label: &str,
    src: &Path,
    dest: &Path,
    mode: u32,
) -> Result<(), VmCliError> {
    let canonical = fs::canonicalize(src).map_err(|e| {
        VmCliError::layered(
            ErrorLayer::Backend,
            format!("VM {label} {}: {e}", src.display()),
        )
    })?;
    if !canonical.is_file() {
        return Err(VmCliError::layered(
            ErrorLayer::Backend,
            format!("VM {label} {} is not a regular file", canonical.display()),
        ));
    }
    if dest.symlink_metadata().is_ok() {
        let _ = fs::remove_file(dest);
    }
    fs::copy(&canonical, dest).map_err(|e| {
        VmCliError::StateIo(format!(
            "copying VM {label} {} -> {}: {e}",
            canonical.display(),
            dest.display()
        ))
    })?;
    fs::set_permissions(dest, fs::Permissions::from_mode(mode))
        .map_err(|e| VmCliError::StateIo(format!("{}: {e}", dest.display())))?;
    Ok(())
}

pub(super) fn artifact_entry_for_file(rel: &str, path: &Path) -> Result<ArtifactEntry, VmCliError> {
    let sha256 = sha256_file_hex(path)
        .map_err(|e| VmCliError::StateIo(format!("{}: {e}", path.display())))?;
    let size_bytes = fs::metadata(path)
        .map_err(|e| VmCliError::StateIo(format!("{}: {e}", path.display())))?
        .len();
    Ok(ArtifactEntry {
        relative_path: rel.to_owned(),
        sha256,
        size_bytes,
        license_id: "Apache-2.0".to_owned(),
        source_url: "https://releases.devcroft.invalid/local".to_owned(),
    })
}

/// Copies a verified set of local microVM artifacts (helper, kernel, initramfs,
/// runtime image) into user-owned storage (`~/.local/share/devcroft/vm-artifacts`)
/// and writes a self-checked `manifest.json` so `devcroft up --runtime vm` works without
/// `--vm-manifest`.
pub fn install_local_vm_bundle(
    req: &InstallLocalVmBundleRequest,
) -> Result<InstalledVmBundleSummary, VmCliError> {
    validate_bundle_version(&req.version)?;
    if req.data_seed.is_some() && req.workload.is_none() {
        return Err(VmCliError::layered(
            ErrorLayer::Config,
            "`--data-seed` requires `--workload`",
        ));
    }
    let out_dir = match &req.out_dir {
        Some(p) => p.clone(),
        None => data_dir()?.join("vm-artifacts"),
    };
    fs::create_dir_all(&out_dir).map_err(|e| VmCliError::StateIo(e.to_string()))?;
    fs::set_permissions(&out_dir, fs::Permissions::from_mode(0o700))
        .map_err(|e| VmCliError::StateIo(e.to_string()))?;

    let bundle_dir = out_dir.join(&req.version);
    fs::create_dir_all(&bundle_dir).map_err(|e| VmCliError::StateIo(e.to_string()))?;
    fs::set_permissions(&bundle_dir, fs::Permissions::from_mode(0o700))
        .map_err(|e| VmCliError::StateIo(e.to_string()))?;

    let helper_dest = bundle_dir.join("devcroft-vm-helper");
    let kernel_dest = bundle_dir.join("Image");
    let initramfs_dest = bundle_dir.join("initramfs.cpio");
    let runtime_dest = bundle_dir.join("runtime.img");
    let prep_dest = bundle_dir.join("prep.img");
    let licenses_dest = bundle_dir.join("LICENSES.txt");

    copy_regular_artifact("helper", &req.helper, &helper_dest, 0o755)?;
    copy_regular_artifact("kernel", &req.kernel, &kernel_dest, 0o644)?;
    copy_regular_artifact("initramfs", &req.initramfs, &initramfs_dest, 0o644)?;
    copy_regular_artifact("runtime_image", &req.runtime_image, &runtime_dest, 0o644)?;
    let workload_entry = match &req.workload {
        Some(w_src) => {
            let w_dest = bundle_dir.join("toolchain.img");
            copy_regular_artifact("workload", w_src, &w_dest, 0o644)?;
            Some(artifact_entry_for_file("toolchain.img", &w_dest)?)
        }
        None => None,
    };
    let data_seed_entry = match &req.data_seed {
        Some(d_src) => {
            let d_dest = bundle_dir.join("data.seed.img");
            copy_regular_artifact("data_seed", d_src, &d_dest, 0o644)?;
            Some(artifact_entry_for_file("data.seed.img", &d_dest)?)
        }
        None => None,
    };
    match &req.preparation_image {
        Some(src) => copy_regular_artifact("preparation_image", src, &prep_dest, 0o644)?,
        None => fs::write(&prep_dest, b"devcroft-local-prep-placeholder\n")
            .map_err(|e| VmCliError::StateIo(format!("{}: {e}", prep_dest.display())))?,
    }
    let store_seed_entry = match &req.store_seed {
        Some(src) => {
            let dest = bundle_dir.join("store.seed.img");
            copy_regular_artifact("store_seed", src, &dest, 0o644)?;
            Some(artifact_entry_for_file("store.seed.img", &dest)?)
        }
        None => None,
    };
    fs::write(&licenses_dest, b"Apache-2.0 GPL-2.0-only\n")
        .map_err(|e| VmCliError::StateIo(format!("{}: {e}", licenses_dest.display())))?;

    let manifest = TrustedArtifactManifestV1 {
        schema: CONTRACT_SCHEMA_V1,
        manifest_version: req.version.clone(),
        min_compatible_controller: "0.0.1".to_owned(),
        max_compatible_controller: "9.9.9".to_owned(),
        publisher_key_id: "local-install".to_owned(),
        signature_ed25519: "a".repeat(128),
        target: GuestTarget::LinuxArm64,
        artifacts: TrustedArtifactsV1 {
            helper: artifact_entry_for_file("devcroft-vm-helper", &helper_dest)?,
            kernel: artifact_entry_for_file("Image", &kernel_dest)?,
            initramfs: artifact_entry_for_file("initramfs.cpio", &initramfs_dest)?,
            runtime_image: artifact_entry_for_file("runtime.img", &runtime_dest)?,
            preparation_image: artifact_entry_for_file("prep.img", &prep_dest)?,
            license_inventory: artifact_entry_for_file("LICENSES.txt", &licenses_dest)?,
            workload: workload_entry,
            data_seed: data_seed_entry,
            store_seed: store_seed_entry,
        },
    };

    let manifest_path = out_dir.join("manifest.json");
    let manifest_bytes =
        serde_json::to_vec_pretty(&manifest).map_err(|e| VmCliError::StateIo(e.to_string()))?;
    {
        let mut f = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&manifest_path)
            .map_err(|e| VmCliError::StateIo(format!("{}: {e}", manifest_path.display())))?;
        f.write_all(&manifest_bytes)
            .and_then(|_| f.sync_all())
            .map_err(|e| VmCliError::StateIo(format!("{}: {e}", manifest_path.display())))?;
    }
    fs::set_permissions(&manifest_path, fs::Permissions::from_mode(0o600))
        .map_err(|e| VmCliError::StateIo(format!("{}: {e}", manifest_path.display())))?;

    let text = fs::read_to_string(&manifest_path)
        .map_err(|e| VmCliError::StateIo(format!("{}: {e}", manifest_path.display())))?;
    let verified = TrustedArtifactManifestV1::from_json_str(&text)
        .map_err(|e| VmCliError::layered(e.layer(), e.to_string()))?;
    verified
        .check_controller_compatible(env!("CARGO_PKG_VERSION"))
        .map_err(|e| VmCliError::layered(e.layer(), e.to_string()))?;

    Ok(InstalledVmBundleSummary {
        manifest_path,
        bundle_dir,
        manifest_version: verified.manifest_version,
        target: verified.target,
        has_workload: verified.artifacts.workload.is_some(),
    })
}

/// Inspects `~/.local/share/devcroft/vm-artifacts/manifest.json` if present.
pub fn inspect_default_vm_bundle() -> Result<Option<InstalledVmBundleSummary>, VmCliError> {
    let out_dir = data_dir()?.join("vm-artifacts");
    let manifest_path = out_dir.join("manifest.json");
    if !manifest_path.is_file() {
        return Ok(None);
    }
    let text = fs::read_to_string(&manifest_path)
        .map_err(|e| VmCliError::StateIo(format!("{}: {e}", manifest_path.display())))?;
    let parsed = TrustedArtifactManifestV1::from_json_str(&text)
        .map_err(|e| VmCliError::layered(e.layer(), e.to_string()))?;
    Ok(Some(InstalledVmBundleSummary {
        manifest_path,
        bundle_dir: out_dir.join(&parsed.manifest_version),
        manifest_version: parsed.manifest_version,
        target: parsed.target,
        has_workload: parsed.artifacts.workload.is_some(),
    }))
}
