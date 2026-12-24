//! Content-addressed agent artifact store (`~/.local/share/devcroft-artifacts/agents`),
//! explicit install pins, store leases, and garbage-collection sweeps.

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use rustls::RootCertStore;
use serde::{Deserialize, Serialize};

use super::AgentPackageError;
use super::abi::{HostPlatform, check_host_compatibility, verify_object_headers};
use super::catalog::Catalog;
use super::extract::{ExtractLimits, extract_artifact, extract_npm_package, verify_extracted_tree};
use super::fetch::{
    ExpectedDigest, FetchLimits, default_root_store, download_digest, download_verified,
};
use super::recipe::{ArtifactDecl, Layout, MacosSignature, RecipeSource, ResolvedRecipe};
use crate::provider::artifacts;

/// Subdirectory inside the agent store holding explicit `agent install` pins.
pub const PINS_DIR: &str = "pins";

/// Staging directory inside the agent store for in-progress downloads/extractions.
pub const STAGING_DIR: &str = ".staging";

/// Metadata persisted for each explicit `agent install` pin (`pins/<object_id>.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledPin {
    pub object_id: String,
    pub recipe: String,
    pub version: String,
    pub source: String,
    pub digest: String,
    pub pinned_at_unix: u64,
}

/// Handle returned by [`materialize`] / [`AgentStore::materialize`]. Holds the
/// shared store lease until the caller records `Meta` or an install pin and
/// drops this handle.
pub struct MaterializedAgent {
    pub resolved: ResolvedRecipe,
    pub object_id: String,
    pub recipe_digest: String,
    pub object_dir: PathBuf,
    pub content_dir: PathBuf,
    pub downloaded: bool,
    _lease: artifacts::StoreLock,
}

/// Controls limits, platform override, and test TLS trust anchors when
/// materializing or installing an agent package.
#[derive(Debug, Clone, Default)]
pub struct MaterializeOptions {
    pub fetch_limits: FetchLimits,
    pub extract_limits: ExtractLimits,
    pub host: Option<HostPlatform>,
    pub custom_roots: Option<Arc<RootCertStore>>,
}

/// Summary of an installed/pinned or cached agent object in the store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreEntry {
    pub object_id: String,
    pub published: bool,
    pub pins: Vec<InstalledPin>,
}

/// Manages `~/.local/share/devcroft-artifacts/agents` (or a custom root in tests).
#[derive(Debug, Clone)]
pub struct AgentStore {
    root: PathBuf,
}

impl AgentStore {
    /// Opens the default per-user agent store (`$HOME/.local/share/devcroft-artifacts/agents`).
    pub fn open_default() -> Result<Self, AgentPackageError> {
        let root = artifacts::root(artifacts::AGENT_STORE)
            .map_err(|e| AgentPackageError::Provider(e.to_string()))?;
        Ok(Self { root })
    }

    /// Opens an agent store at a specific directory (primarily for tests).
    pub fn open_at(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Root path of this store.
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn store_lock_path(&self) -> PathBuf {
        self.root.join(".store.lock")
    }

    fn object_lock_path(&self, object_id: &str) -> PathBuf {
        self.root.join(format!(".{object_id}.lock"))
    }

    fn pins_dir(&self) -> PathBuf {
        self.root.join(PINS_DIR)
    }

    fn staging_parent(&self) -> PathBuf {
        self.root.join(STAGING_DIR)
    }

    fn pin_file_path(&self, object_id: &str) -> PathBuf {
        self.pins_dir().join(format!("{object_id}.json"))
    }

    /// Resolves compatibility, acquires the shared store lease BEFORE any download,
    /// materializes & verifies the object under `.object_id.lock`, and returns
    /// [`MaterializedAgent`] still holding the shared store lease.
    pub fn materialize(
        &self,
        resolved: ResolvedRecipe,
        opts: &MaterializeOptions,
    ) -> Result<MaterializedAgent, AgentPackageError> {
        let host = match &opts.host {
            Some(h) => h.clone(),
            None => HostPlatform::current()?,
        };
        check_host_compatibility(&resolved, &host)?;

        let object_id = resolved.object_id();
        let recipe_digest = resolved.recipe_digest();
        let object_dir = self.root.join(&object_id);
        let content_dir = object_dir.join("content");

        // Shared store lease first (never holds a sandbox lifecycle lock).
        let lease = artifacts::lock(&self.store_lock_path(), false)
            .map_err(|e| AgentPackageError::Provider(e.to_string()))?;

        // Per-object exclusive lock while checking/downloading/publishing.
        let _obj_lock = artifacts::lock(&self.object_lock_path(&object_id), true)
            .map_err(|e| AgentPackageError::Provider(e.to_string()))?;

        if object_dir.join(artifacts::RECEIPT).is_file() && content_dir.is_dir() {
            return Ok(MaterializedAgent {
                resolved,
                object_id,
                recipe_digest,
                object_dir,
                content_dir,
                downloaded: false,
                _lease: lease,
            });
        }

        // Remove any incomplete object remnants from a crashed prior attempt.
        if object_dir.exists() {
            artifacts::remove_object(&object_dir).map_err(|e| {
                AgentPackageError::Provider(format!("{}: {e}", object_dir.display()))
            })?;
        }

        let staging_dir = self.staging_parent().join(format!(
            "{object_id}-{}-{:x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&staging_dir)
            .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", staging_dir.display())))?;
        let _staging_guard = StagingGuard(staging_dir.clone());

        let downloads_dir = staging_dir.join("downloads");
        let stage_content = staging_dir.join("content");
        std::fs::create_dir_all(&downloads_dir).map_err(|e| {
            AgentPackageError::Provider(format!("{}: {e}", downloads_dir.display()))
        })?;
        std::fs::create_dir_all(&stage_content).map_err(|e| {
            AgentPackageError::Provider(format!("{}: {e}", stage_content.display()))
        })?;

        let mut sorted_artifacts: Vec<ArtifactDecl> = resolved.artifacts.clone();
        sorted_artifacts.sort();
        // Which artifact's signing policy each extracted inode belongs to: a
        // hard link from one artifact into another's file shares the bytes,
        // and re-signing in place would change the other artifact.
        let mut owners: BTreeMap<(u64, u64), Option<MacosSignature>> = BTreeMap::new();
        for (idx, art) in sorted_artifacts.iter().enumerate() {
            // Artifacts never overwrite each other's files (extraction
            // creates every file new), so the names that appear now are
            // this one's; a hard link among them may still share an earlier
            // artifact's inode.
            let before = regular_files(&stage_content)?;
            if art.layout == Layout::NpmLock {
                install_npm_tree(art, idx, &downloads_dir, &stage_content, opts)?;
            } else {
                let payload_path = downloads_dir.join(format!("artifact-{idx}.bin"));
                download_verified(
                    &art.url,
                    art.sha256_hex(),
                    &payload_path,
                    opts.fetch_limits,
                    opts.custom_roots.clone(),
                )?;
                extract_artifact(art, &payload_path, &stage_content, opts.extract_limits)?;
            }
            let added: Vec<PathBuf> = regular_files(&stage_content)?
                .difference(&before)
                .cloned()
                .collect();
            let mut inodes = Vec::with_capacity(added.len());
            for path in &added {
                let meta = std::fs::symlink_metadata(path)
                    .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", path.display())))?;
                let inode = (meta.dev(), meta.ino());
                if let Some(owner) = owners.get(&inode)
                    && *owner != art.macos_signature
                {
                    return Err(AgentPackageError::Provider(format!(
                        "artifact `{}`: `{}` is a hard link to a file of another artifact with a \
                         different macos_signature; re-signing it would change that artifact's \
                         bytes",
                        art.url,
                        path.strip_prefix(&stage_content).unwrap_or(path).display()
                    )));
                }
                inodes.push(inode);
            }
            if art.macos_signature.is_some() {
                resign_artifact(art, &stage_content, &added)?;
            }
            for inode in inodes {
                owners.entry(inode).or_insert(art.macos_signature);
            }
        }

        // Verify tree hygiene, entrypoints, and every native binary/shared library.
        verify_extracted_tree(&stage_content)?;
        verify_object_headers(&stage_content, &resolved)?;

        // Move writable content into place while still unpublished (no receipt
        // yet), then seal read-only and compute content digest without executing
        // anything (renaming an already-read-only directory fails EACCES on macOS
        // APFS because `..` update requires directory write mode).
        std::fs::create_dir_all(&object_dir)
            .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", object_dir.display())))?;
        if let Err(e) = std::fs::rename(&stage_content, &content_dir) {
            let _ = artifacts::remove_object(&object_dir);
            return Err(AgentPackageError::Provider(format!(
                "publishing {} -> {}: {e}",
                stage_content.display(),
                content_dir.display()
            )));
        }
        if let Err(e) = seal_canonical(&content_dir) {
            let _ = artifacts::remove_object(&object_dir);
            return Err(AgentPackageError::Provider(format!(
                "{}: {e}",
                content_dir.display()
            )));
        }
        let sealed_digest = match artifacts::installed_digest(artifacts::AGENT_STORE, &content_dir)
        {
            Ok(d) => d,
            Err(e) => {
                let _ = artifacts::remove_object(&object_dir);
                return Err(AgentPackageError::Provider(e.to_string()));
            }
        };

        let pending = staging_dir.join("complete.pending");
        let receipt = object_dir.join(artifacts::RECEIPT);
        if let Err(e) = std::fs::write(&pending, &sealed_digest)
            .and_then(|()| std::fs::rename(&pending, &receipt))
        {
            let _ = artifacts::remove_object(&object_dir);
            return Err(AgentPackageError::Provider(format!(
                "writing receipt {}: {e}",
                receipt.display()
            )));
        }

        Ok(MaterializedAgent {
            resolved,
            object_id,
            recipe_digest,
            object_dir,
            content_dir,
            downloaded: true,
            _lease: lease,
        })
    }

    /// Materializes `recipe` (for `host` or current platform) and atomically writes
    /// an explicit install pin under `pins/<object_id>.json` while holding the lease.
    pub fn install(
        &self,
        catalog: &Catalog,
        name: &str,
        version: Option<&str>,
        auth_mode: Option<&str>,
        opts: &MaterializeOptions,
    ) -> Result<InstalledPin, AgentPackageError> {
        let host = match &opts.host {
            Some(h) => h.clone(),
            None => HostPlatform::current()?,
        };
        let loaded = catalog.find(name, version)?;
        let resolved = loaded.resolve(&host.platform_id, auth_mode)?;
        let mat = self.materialize(resolved, opts)?;

        let pin = InstalledPin {
            object_id: mat.object_id.clone(),
            recipe: mat.resolved.name.clone(),
            version: mat.resolved.version.clone(),
            source: mat.resolved.source.display_label(),
            digest: mat.recipe_digest.clone(),
            pinned_at_unix: now_unix(),
        };
        std::fs::create_dir_all(self.pins_dir()).map_err(|e| {
            AgentPackageError::Provider(format!("{}: {e}", self.pins_dir().display()))
        })?;
        let pin_path = self.pin_file_path(&pin.object_id);
        let tmp_pin = self.pins_dir().join(format!(
            ".{}.pin.tmp.{}.{:x}",
            pin.object_id,
            std::process::id(),
            rand::random::<u64>()
        ));
        let bytes = serde_json::to_vec_pretty(&pin)
            .map_err(|e| AgentPackageError::Provider(format!("serializing pin: {e}")))?;
        std::fs::write(&tmp_pin, bytes)
            .and_then(|()| std::fs::rename(&tmp_pin, &pin_path))
            .map_err(|e| {
                let _ = std::fs::remove_file(&tmp_pin);
                AgentPackageError::Provider(format!("{}: {e}", pin_path.display()))
            })?;
        drop(mat);
        Ok(pin)
    }

    /// Removes explicit install pin(s) matching `name` (and optional `version`),
    /// then sweeps any unreferenced objects under the exclusive store lock.
    pub fn uninstall(
        &self,
        name: &str,
        version: Option<&str>,
        sandbox_refs: &BTreeSet<String>,
    ) -> Result<Vec<InstalledPin>, AgentPackageError> {
        if !self.root.exists() {
            return Err(AgentPackageError::Config(format!(
                "agent `{name}`{} is not installed",
                version.map(|v| format!(" ({v})")).unwrap_or_default()
            )));
        }
        let _excl = artifacts::lock(&self.store_lock_path(), true)
            .map_err(|e| AgentPackageError::Provider(e.to_string()))?;

        let pins = read_pins_in(&self.pins_dir())?;
        let mut removed = Vec::new();
        for pin in pins {
            if pin.recipe == name && version.is_none_or(|v| v == pin.version) {
                let path = self.pin_file_path(&pin.object_id);
                match std::fs::remove_file(&path) {
                    Ok(()) => removed.push(pin),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => {
                        return Err(AgentPackageError::Provider(format!(
                            "{}: {e}",
                            path.display()
                        )));
                    }
                }
            }
        }
        if removed.is_empty() {
            return Err(AgentPackageError::Config(format!(
                "agent `{name}`{} is not installed",
                version.map(|v| format!(" ({v})")).unwrap_or_default()
            )));
        }

        self.sweep_locked(sandbox_refs)?;
        Ok(removed)
    }

    /// Returns all currently pinned object IDs in `pins/`.
    pub fn pinned_object_ids(&self) -> Result<BTreeSet<String>, AgentPackageError> {
        Ok(read_pins_in(&self.pins_dir())?
            .into_iter()
            .map(|p| p.object_id)
            .collect())
    }

    /// Reads all valid pin records in this store.
    pub fn list_pins(&self) -> Result<Vec<InstalledPin>, AgentPackageError> {
        read_pins_in(&self.pins_dir())
    }

    /// Reads store state (`object_id`, published receipt, associated pins).
    pub fn list_entries(&self) -> Result<Vec<StoreEntry>, AgentPackageError> {
        let pins = self.list_pins()?;
        let mut by_id: std::collections::BTreeMap<String, StoreEntry> = Default::default();
        if self.root.exists() {
            let rd = std::fs::read_dir(&self.root).map_err(|e| {
                AgentPackageError::Provider(format!("{}: {e}", self.root.display()))
            })?;
            for entry in rd {
                let entry = entry.map_err(|e| {
                    AgentPackageError::Provider(format!("{}: {e}", self.root.display()))
                })?;
                let name = entry.file_name().to_string_lossy().into_owned();
                if artifacts::is_object_id(&name) && entry.path().is_dir() {
                    let published = entry.path().join(artifacts::RECEIPT).is_file();
                    by_id.insert(
                        name.clone(),
                        StoreEntry {
                            object_id: name,
                            published,
                            pins: Vec::new(),
                        },
                    );
                }
            }
        }
        for pin in pins {
            let entry = by_id
                .entry(pin.object_id.clone())
                .or_insert_with(|| StoreEntry {
                    object_id: pin.object_id.clone(),
                    published: false,
                    pins: Vec::new(),
                });
            entry.pins.push(pin);
        }
        Ok(by_id.into_values().collect())
    }

    /// Takes the exclusive store lock and sweeps every object referenced by
    /// neither `sandbox_refs` nor an explicit pin in `pins/`.
    pub fn sweep(&self, sandbox_refs: &BTreeSet<String>) -> Result<(), AgentPackageError> {
        if !self.root.exists() {
            return Ok(());
        }
        let _excl = artifacts::lock(&self.store_lock_path(), true)
            .map_err(|e| AgentPackageError::Provider(e.to_string()))?;
        self.sweep_locked(sandbox_refs)
    }

    /// Sweeps unreferenced objects and stale staging directories while the caller
    /// already holds `.store.lock` exclusively.
    pub fn sweep_locked(&self, sandbox_refs: &BTreeSet<String>) -> Result<(), AgentPackageError> {
        let mut combined = sandbox_refs.clone();
        combined.extend(self.pinned_object_ids()?);

        // No process holds a shared lease when `.store.lock` is held exclusively,
        // so any leftover `.staging/` subtree is abandoned staging from a killed run.
        let staging = self.staging_parent();
        if staging.exists() {
            artifacts::remove_object(&staging)
                .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", staging.display())))?;
        }
        artifacts::sweep_unreferenced(artifacts::AGENT_STORE, &self.root, &combined)
            .map_err(|e| AgentPackageError::Provider(e.to_string()))
    }
}

/// Convenience helper returning all pinned object IDs in the default agent store.
pub fn pinned_object_ids() -> Result<BTreeSet<String>, AgentPackageError> {
    let store = AgentStore::open_default()?;
    store.pinned_object_ids()
}

/// Convenience helper for host `materialize` on the default agent store.
pub fn materialize(
    resolved: ResolvedRecipe,
    opts: &MaterializeOptions,
) -> Result<MaterializedAgent, AgentPackageError> {
    AgentStore::open_default()?.materialize(resolved, opts)
}

/// Convenience helper for host `agent install`.
pub fn install(
    name: &str,
    version: Option<&str>,
    auth_mode: Option<&str>,
) -> Result<InstalledPin, AgentPackageError> {
    let catalog = Catalog::load()?;
    AgentStore::open_default()?.install(
        &catalog,
        name,
        version,
        auth_mode,
        &MaterializeOptions::default(),
    )
}

/// Convenience helper for host `agent uninstall`.
pub fn uninstall(
    name: &str,
    version: Option<&str>,
) -> Result<Vec<InstalledPin>, AgentPackageError> {
    let refs = crate::lifecycle::recorded_artifact_objects().map_err(|e| {
        AgentPackageError::Provider(format!("reading sandbox object references: {e}"))
    })?;
    AgentStore::open_default()?.uninstall(name, version, &refs)
}

/// Convenience helper reading store entries and pins for `agent list`.
pub fn list_store_state() -> Result<Vec<StoreEntry>, AgentPackageError> {
    AgentStore::open_default()?.list_entries()
}

/// Returns a helpful label matching a catalog recipe to pins in the default store.
pub fn is_recipe_installed(
    pins: &[InstalledPin],
    source: &RecipeSource,
    name: &str,
    version: &str,
    object_id: Option<&str>,
) -> bool {
    let src_label = source.display_label();
    pins.iter().any(|p| {
        p.recipe == name
            && p.version == version
            && object_id.map_or_else(|| p.source == src_label, |id| p.object_id == id)
    })
}

fn read_pins_in(pins_dir: &Path) -> Result<Vec<InstalledPin>, AgentPackageError> {
    if !pins_dir.exists() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    let rd = std::fs::read_dir(pins_dir)
        .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", pins_dir.display())))?;
    for entry in rd {
        let entry = entry
            .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", pins_dir.display())))?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let bytes = std::fs::read(&path)
            .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", path.display())))?;
        let pin: InstalledPin = serde_json::from_slice(&bytes)
            .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", path.display())))?;
        out.push(pin);
    }
    out.sort_by(|a, b| a.recipe.cmp(&b.recipe).then(a.version.cmp(&b.version)));
    Ok(out)
}

/// Every regular file under `root`, without following symlinks.
/// Installs an `npm-lock` artifact's packages under its `dest`
/// (`add-claude-agent-recipe`): each tarball is checked against its SHA-512
/// integrity and unpacked at its lockfile path, then each top-level
/// package's commands are linked into `node_modules/.bin` and made
/// executable, as npm does. No package script runs.
fn install_npm_tree(
    art: &ArtifactDecl,
    idx: usize,
    downloads_dir: &Path,
    stage_content: &Path,
    opts: &MaterializeOptions,
) -> Result<(), AgentPackageError> {
    let npm = art.npm.as_ref().ok_or_else(|| {
        AgentPackageError::Provider(format!(
            "npm-lock artifact `{}` carries no package list",
            art.url
        ))
    })?;
    // The digest is what the object id covers: a list that doesn't match
    // it isn't the list the recipe resolved.
    if npm.digest() != art.sha256 {
        return Err(AgentPackageError::Provider(format!(
            "npm-lock artifact `{}`: its package list doesn't match its digest {}",
            art.url, art.sha256
        )));
    }
    let dest = art
        .dest
        .as_deref()
        .map(|d| d.trim_end_matches('/'))
        .ok_or_else(|| {
            AgentPackageError::Provider(format!("npm-lock artifact `{}` has no `dest`", art.url))
        })?;
    // One trust store for every package, not one per download.
    let roots = opts
        .custom_roots
        .clone()
        .unwrap_or_else(|| Arc::new(default_root_store()));
    for (i, pkg) in npm.packages.iter().enumerate() {
        let sha512 = pkg.sha512().filter(|_| pkg.url.starts_with(&art.url)).ok_or_else(|| {
            AgentPackageError::Provider(format!(
                "npm-lock artifact `{}`: package `{}` is not a SHA-512 tarball under the registry",
                art.url, pkg.path
            ))
        })?;
        let payload = downloads_dir.join(format!("artifact-{idx}-npm-{i}.tgz"));
        download_digest(
            &pkg.url,
            ExpectedDigest::Sha512(sha512),
            &payload,
            opts.fetch_limits,
            Some(Arc::clone(&roots)),
        )?;
        extract_npm_package(
            &payload,
            stage_content,
            &format!("{dest}/{}", pkg.path),
            opts.extract_limits,
        )
        .map_err(|e| match e {
            AgentPackageError::Provider(m) => {
                AgentPackageError::Provider(format!("npm package `{}`: {m}", pkg.path))
            }
            other => other,
        })?;
        let _ = std::fs::remove_file(&payload);
    }

    let modules = stage_content.join(dest).join("node_modules");
    for pkg in npm.packages.iter().filter(|p| p.is_top_level()) {
        let pkg_dir = stage_content.join(dest).join(&pkg.path);
        let canon_pkg = pkg_dir
            .canonicalize()
            .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", pkg_dir.display())))?;
        for (name, rel) in &pkg.bin {
            let target = pkg_dir.join(rel);
            let canon = target
                .canonicalize()
                .ok()
                .filter(|c| c.starts_with(&canon_pkg) && c.is_file())
                .ok_or_else(|| {
                    AgentPackageError::Provider(format!(
                        "npm package `{}`: bin `{name}` (`{rel}`) is not a file inside the package",
                        pkg.path
                    ))
                })?;
            let mode = std::fs::metadata(&canon)
                .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", canon.display())))?
                .mode();
            std::fs::set_permissions(
                &canon,
                std::fs::Permissions::from_mode((mode & 0o777) | 0o555),
            )
            .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", canon.display())))?;
            let bin_dir = modules.join(".bin");
            std::fs::create_dir_all(&bin_dir)
                .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", bin_dir.display())))?;
            let link = bin_dir.join(name);
            std::os::unix::fs::symlink(format!("../{}/{rel}", pkg.name()), &link)
                .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", link.display())))?;
        }
    }
    Ok(())
}

fn regular_files(root: &Path) -> Result<BTreeSet<PathBuf>, AgentPackageError> {
    let io =
        |p: &Path, e: std::io::Error| AgentPackageError::Provider(format!("{}: {e}", p.display()));
    let mut out = BTreeSet::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).map_err(|e| io(&dir, e))? {
            let path = entry.map_err(|e| io(&dir, e))?.path();
            let meta = std::fs::symlink_metadata(&path).map_err(|e| io(&path, e))?;
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                out.insert(path);
            }
        }
    }
    Ok(out)
}

/// Replace the signature of every signable Mach-O image the artifact `art`
/// added under `stage` with devcroft's ad-hoc one (`add-agent-adhoc-resign`
/// D2, D3); an image already ad-hoc without the hardened runtime is kept as
/// it is. Runs after the published digest verified, before the header check
/// sees the bytes that will run. An artifact that yields no signable image,
/// or a file the signer refuses, fails materialization; staging is removed
/// and nothing is published.
fn resign_artifact(
    art: &ArtifactDecl,
    stage: &Path,
    added: &[PathBuf],
) -> Result<(), AgentPackageError> {
    let mut signed = 0usize;
    for path in added {
        let rel = path.strip_prefix(stage).unwrap_or(path);
        match crate::macho::adhoc::sign_file(path) {
            Ok(Some(s)) => signed += s.slices + s.kept,
            Ok(None) => {}
            Err(e) => {
                return Err(AgentPackageError::Provider(format!(
                    "artifact `{}`: re-signing `{}` ad-hoc (macos_signature) refused: {e}",
                    art.url,
                    rel.display()
                )));
            }
        }
    }
    if signed == 0 {
        return Err(AgentPackageError::Provider(format!(
            "artifact `{}` declares macos_signature = \"adhoc\" but yields no signable Mach-O \
             image (an executable, dylib or bundle)",
            art.url
        )));
    }
    Ok(())
}

/// Seals a published object with modes that don't depend on the process's
/// `umask`, since the receipt digest covers every mode: directories `0555`,
/// files `0555` when the archive marked them executable and `0444`
/// otherwise; symlinks untouched. Children first, so a directory loses its
/// write bit last.
fn seal_canonical(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Ok(());
    }
    let mode = if meta.is_dir() {
        for entry in std::fs::read_dir(path)? {
            seal_canonical(&entry?.path())?;
        }
        0o555
    } else if meta.permissions().mode() & 0o111 != 0 {
        0o555
    } else {
        0o444
    };
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

struct StagingGuard(PathBuf);

impl Drop for StagingGuard {
    fn drop(&mut self) {
        if self.0.exists() {
            let _ = artifacts::remove_object(&self.0);
        }
    }
}
