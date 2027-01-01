//! Locked pixi materialization (`add-pixi-provider`, `add-confined-materialization`).
//!
//! pixi installs a byte copy of the project's manifest and lock into an
//! immutable object under `~/.local/share/devcroft-artifacts/pixi/`, confined
//! (`add-confined-materialization` C1, `lifecycle::materialize`): it writes
//! only that object, its package cache included, reaches only the lock's
//! hosts, and never sees the caller's home or keychain. Activation is emitted
//! as text by a confined `pixi shell-hook` on every `up`, its staging paths
//! are rewritten to the project, and it runs once in confined provisioning.
//! Host-side, pixi runs only `--version`.
//!
//! What Group 0 measured for pixi 0.84.2, and what follows from it:
//! - installing a PyPI package runs the environment's own interpreter, and an
//!   editable or sdist package its build backend; both now run confined, and
//!   an in-tree package makes the object the project's own (C5);
//! - the macOS binary consults the user's keychain whatever `HOME` says, so
//!   it installs with every keychain service denied (it needs none for TLS),
//!   and a channel on any HTTPS host is admitted;
//! - pixi drops a missing activation script from the hook text, so the
//!   staging workspace carries a placeholder for each script that exists;
//! - an executable needing a host library outside the profile's inventory
//!   (tk's `wish` needing `libX11`) is named in one warning and not granted
//!   it (owner decision), rather than refusing every Python environment.
use super::{ProviderError, Resolution, ServiceSupport, artifacts, capture};
use serde_norway::Value as Yaml;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use toml::Value;

pub(crate) const PROVIDER: &str = "pixi";
pub(crate) const ADAPTER: &str = "pixi-confined-1";
pub(crate) const QUALIFIED_VERSION: &str = "0.84.2";
const LOCK_VERSION: i64 = 7;
/// The glibc a VM-mode guest gets (`vm::prepare_vm`).
pub(crate) const GUEST_GLIBC: &str = "2.42";
/// `.pixi/config.toml` keys that change neither the bytes installed, nor what
/// executes, nor network authority (Group 0, from pixi's `Config` struct).
const ADMITTED_CONFIG: &[&str] = &[
    // Conda post-link scripts run inside the materialization boundary,
    // where they can write only the object (`add-confined-materialization`
    // 3.3).
    "run-post-link-scripts",
    "concurrency",
    "pinning-strategy",
    "change-ps1",
    "default-channels",
    "exclude-newer",
];

fn fail(message: impl Into<String>) -> ProviderError {
    ProviderError::ResolutionFailed(format!("pixi: {}", message.into()))
}

fn io(path: &Path) -> impl Fn(std::io::Error) -> ProviderError + '_ {
    move |e| fail(format!("{}: {e}", path.display()))
}

/// The conda subdir of this host, when its runtime has been qualified.
pub(crate) fn target() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Some("osx-arm64"),
        ("linux", "aarch64") if cfg!(target_env = "gnu") => Some("linux-aarch64"),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Kind {
    PixiToml,
    Pyproject,
}

/// The project's `[env.pixi]`, read from the same `devcroft.toml` `up` used.
fn selection(
    root: &Path,
) -> Result<
    (
        Option<String>,
        String,
        Option<crate::config::MacosSdkSelector>,
    ),
    ProviderError,
> {
    let path = root.join(crate::config::MANIFEST_FILE_NAME);
    let text = std::fs::read_to_string(&path).map_err(io(&path))?;
    let (manifest, _) = crate::config::parse(&text).map_err(|e| fail(e.to_string()))?;
    let pixi = manifest.env.pixi.unwrap_or_default();
    Ok((
        pixi.manifest,
        pixi.environment.unwrap_or_else(|| "default".to_owned()),
        pixi.macos_sdk,
    ))
}

const MACOS_SDK_ROOTS: &[&str] = &[
    "/Library/Developer/CommandLineTools/SDKs",
    "/Applications/Xcode.app/Contents/Developer/Platforms/MacOSX.platform/Developer/SDKs",
];

#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedMacosSdk {
    path: String,
    version: String,
    settings_sha256: String,
}

fn parse_sdk_version(version: &str) -> Vec<u64> {
    version
        .split('.')
        .map(|part| part.parse::<u64>().unwrap_or(0))
        .collect()
}

fn inspect_macos_sdk_dir(candidate: &Path) -> Option<ResolvedMacosSdk> {
    let canon_sdk = std::fs::canonicalize(candidate).ok()?;
    if !std::fs::metadata(&canon_sdk).ok()?.is_dir() {
        return None;
    }
    let sdk_name = canon_sdk.file_name()?.to_str()?;
    if !(sdk_name.starts_with("MacOSX") && sdk_name.ends_with(".sdk")) {
        return None;
    }
    let parent_name = canon_sdk.parent()?.file_name()?.to_str()?;
    if parent_name != "SDKs" {
        return None;
    }
    let settings_path = canon_sdk.join("SDKSettings.json");
    let canon_settings = std::fs::canonicalize(&settings_path).ok()?;
    if !canon_settings.starts_with(&canon_sdk)
        || !std::fs::metadata(&canon_settings).ok()?.is_file()
    {
        return None;
    }
    let bytes = std::fs::read(&canon_settings).ok()?;
    let json: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let version = json
        .get("Version")
        .and_then(serde_json::Value::as_str)
        .filter(|v| !v.is_empty())?
        .to_owned();
    let digest = Sha256::digest(&bytes);
    let settings_sha256: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    Some(ResolvedMacosSdk {
        path: canon_sdk.to_string_lossy().into_owned(),
        version,
        settings_sha256,
    })
}

fn scan_sdk_roots(roots: &[PathBuf]) -> (Vec<String>, Vec<ResolvedMacosSdk>) {
    let mut default_targets: Vec<String> = Vec::new();
    let mut by_path: BTreeMap<String, ResolvedMacosSdk> = BTreeMap::new();

    for root in roots {
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        let default_link = root.join("MacOSX.sdk");
        if let Some(resolved) = inspect_macos_sdk_dir(&default_link)
            && !default_targets.contains(&resolved.path)
        {
            default_targets.push(resolved.path.clone());
        }
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str() else {
                continue;
            };
            if !(name.starts_with("MacOSX") && name.ends_with(".sdk")) {
                continue;
            }
            if let Some(resolved) = inspect_macos_sdk_dir(&entry.path()) {
                by_path.entry(resolved.path.clone()).or_insert(resolved);
            }
        }
    }

    let mut candidates: Vec<ResolvedMacosSdk> = by_path.into_values().collect();
    candidates.sort_by(|a, b| {
        parse_sdk_version(&a.version)
            .cmp(&parse_sdk_version(&b.version))
            .then_with(|| a.path.cmp(&b.path))
    });
    (default_targets, candidates)
}

fn discover_macos_sdk_in(
    roots: &[PathBuf],
    selector: &crate::config::MacosSdkSelector,
) -> Result<ResolvedMacosSdk, ProviderError> {
    let (default_targets, candidates) = scan_sdk_roots(roots);
    match selector {
        crate::config::MacosSdkSelector::Disabled => {
            Err(fail("macOS SDK resolution was requested while disabled"))
        }
        crate::config::MacosSdkSelector::Default => {
            for target in &default_targets {
                if let Some(found) = candidates.iter().find(|c| &c.path == target) {
                    return Ok(found.clone());
                }
            }
            candidates.last().cloned().ok_or_else(|| {
                fail(
                    "no verified macOS SDK found under /Library/Developer/CommandLineTools/SDKs \
                     or /Applications/Xcode.app/Contents/Developer/Platforms/MacOSX.platform/Developer/SDKs; \
                     install Apple Command Line Tools (`xcode-select --install`) or Xcode",
                )
            })
        }
        crate::config::MacosSdkSelector::Version(requested) => {
            if let Some(exact) = candidates.iter().rfind(|c| c.version == *requested) {
                return Ok(exact.clone());
            }
            let prefix = format!("{requested}.");
            if let Some(prefixed) = candidates
                .iter()
                .filter(|c| c.version.starts_with(&prefix))
                .max_by(|a, b| {
                    parse_sdk_version(&a.version)
                        .cmp(&parse_sdk_version(&b.version))
                        .then_with(|| a.path.cmp(&b.path))
                })
            {
                return Ok(prefixed.clone());
            }
            let mut versions: Vec<&str> = candidates.iter().map(|c| c.version.as_str()).collect();
            versions.dedup();
            let discovered = if versions.is_empty() {
                "none".to_owned()
            } else {
                versions.join(", ")
            };
            Err(fail(format!(
                "requested macOS SDK version `{requested}` was not found (discovered versions: {discovered})"
            )))
        }
    }
}

fn discover_macos_sdk(
    selector: &crate::config::MacosSdkSelector,
) -> Result<ResolvedMacosSdk, ProviderError> {
    let roots: Vec<PathBuf> = MACOS_SDK_ROOTS.iter().map(PathBuf::from).collect();
    let (_, canonical_candidates) = scan_sdk_roots(&roots);
    if !canonical_candidates.is_empty() {
        return discover_macos_sdk_in(&roots, selector);
    }
    // Fallback to clean `xcrun --sdk macosx --show-sdk-path` only when
    // neither canonical SDK directory has verified candidates.
    if let Ok(output) = Command::new("/usr/bin/xcrun")
        .env_clear()
        .args(["--sdk", "macosx", "--show-sdk-path"])
        .output()
        && output.status.success()
        && let Ok(raw_path) = std::str::from_utf8(&output.stdout)
    {
        let trimmed = raw_path.trim();
        if !trimmed.is_empty()
            && let Some(resolved) = inspect_macos_sdk_dir(Path::new(trimmed))
            && let Some(parent) = Path::new(&resolved.path).parent()
        {
            return discover_macos_sdk_in(&[parent.to_path_buf()], selector);
        }
    }
    discover_macos_sdk_in(&roots, selector)
}

pub(crate) fn macos_sdk_grant(root: &Path) -> Result<Option<String>, ProviderError> {
    let (_, _, macos_sdk) = selection(root)?;
    macos_sdk_grant_for(macos_sdk.as_ref())
}

pub(crate) fn macos_sdk_grant_effective(
    effective_pixi: Option<&crate::config::PixiSelection>,
) -> Result<Option<String>, ProviderError> {
    macos_sdk_grant_for(effective_pixi.and_then(|p| p.macos_sdk.as_ref()))
}

fn macos_sdk_grant_for(
    macos_sdk: Option<&crate::config::MacosSdkSelector>,
) -> Result<Option<String>, ProviderError> {
    let Some(selector) = macos_sdk.filter(|s| s.is_enabled()) else {
        return Ok(None);
    };
    if !cfg!(target_os = "macos") {
        return Err(fail(
            "`env.pixi.macos_sdk` is only supported on macOS hosts",
        ));
    }
    Ok(Some(discover_macos_sdk(selector)?.path))
}

fn is_pixi_pyproject(path: &Path) -> Result<bool, ProviderError> {
    let text = std::fs::read_to_string(path).map_err(io(path))?;
    let table: toml::Table =
        toml::from_str(&text).map_err(|e| fail(format!("{}: {e}", path.display())))?;
    Ok(table
        .get("tool")
        .and_then(|t| t.get("pixi"))
        .is_some_and(Value::is_table))
}

/// The selected workspace file, relative to the root, and its kind.
fn discover(root: &Path, selector: Option<&str>) -> Result<(String, Kind), ProviderError> {
    if let Some(selector) = selector {
        let path = root.join(selector);
        let meta = std::fs::symlink_metadata(&path).map_err(io(&path))?;
        let real = path.canonicalize().map_err(io(&path))?;
        if !meta.is_file() || !real.starts_with(root) {
            return Err(fail(format!(
                "env.pixi.manifest {selector} must be a regular file inside the project"
            )));
        }
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        return if name == "pyproject.toml" {
            if !is_pixi_pyproject(&path)? {
                return Err(fail(format!(
                    "{selector} has no [tool.pixi] table, so it is not a pixi workspace"
                )));
            }
            Ok((selector.to_owned(), Kind::Pyproject))
        } else if name.ends_with(".toml") {
            Ok((selector.to_owned(), Kind::PixiToml))
        } else {
            Err(fail(format!("{selector} is not a pixi manifest")))
        };
    }
    let pixi = root.join("pixi.toml").is_file();
    let pyproject =
        root.join("pyproject.toml").is_file() && is_pixi_pyproject(&root.join("pyproject.toml"))?;
    match (pixi, pyproject) {
        (true, false) => Ok(("pixi.toml".into(), Kind::PixiToml)),
        (false, true) => Ok(("pyproject.toml".into(), Kind::Pyproject)),
        (true, true) => Err(fail(
            "both pixi.toml and pyproject.toml with [tool.pixi] exist; select one with \
             [env.pixi] manifest",
        )),
        (false, false) => Err(fail(
            "no pixi.toml, and no pyproject.toml with [tool.pixi]; run `pixi init` and `pixi lock`",
        )),
    }
}

fn relative_inside(root: &Path, text: &str, key: &str) -> Result<PathBuf, ProviderError> {
    let rel = Path::new(text);
    if text.is_empty()
        || rel.is_absolute()
        || rel.components().any(|c| {
            !matches!(
                c,
                std::path::Component::Normal(_) | std::path::Component::CurDir
            )
        })
    {
        return Err(fail(format!(
            "{key}: {text} must be a relative path inside the project"
        )));
    }
    let path = root.join(rel);
    if let Ok(real) = path.canonicalize()
        && !real.starts_with(root)
    {
        return Err(fail(format!("{key}: {text} leaves the project")));
    }
    Ok(rel.to_path_buf())
}

/// Every activation script the manifest names, at workspace, target, feature
/// and feature-target level, in declaration order.
fn activation_scripts(root: &Path, table: &toml::Table) -> Result<Vec<PathBuf>, ProviderError> {
    fn scripts_of(
        root: &Path,
        holder: &toml::Table,
        at: &str,
        out: &mut Vec<PathBuf>,
    ) -> Result<(), ProviderError> {
        let Some(activation) = holder.get("activation") else {
            return Ok(());
        };
        let Some(scripts) = activation.get("scripts") else {
            return Ok(());
        };
        let list = scripts
            .as_array()
            .ok_or_else(|| fail(format!("{at}activation.scripts must be a list")))?;
        for script in list {
            let text = script
                .as_str()
                .ok_or_else(|| fail(format!("{at}activation.scripts must name files")))?;
            let path = relative_inside(root, text, &format!("{at}activation.scripts"))?;
            if !out.contains(&path) {
                out.push(path);
            }
        }
        Ok(())
    }
    fn with_targets(
        root: &Path,
        holder: &toml::Table,
        at: &str,
        out: &mut Vec<PathBuf>,
    ) -> Result<(), ProviderError> {
        scripts_of(root, holder, at, out)?;
        if let Some(targets) = holder.get("target").and_then(Value::as_table) {
            for (name, target) in targets {
                if let Some(target) = target.as_table() {
                    scripts_of(root, target, &format!("{at}target.{name}."), out)?;
                }
            }
        }
        Ok(())
    }
    let mut out = vec![];
    with_targets(root, table, "", &mut out)?;
    if let Some(features) = table.get("feature").and_then(Value::as_table) {
        for (name, feature) in features {
            if let Some(feature) = feature.as_table() {
                with_targets(root, feature, &format!("feature.{name}."), &mut out)?;
            }
        }
    }
    Ok(out)
}

/// The project's `.pixi/config.toml`, which pixi always merges: every key
/// outside the admitted set is refused by name.
fn check_project_config(bytes: &[u8], path: &Path) -> Result<(), ProviderError> {
    let text = std::str::from_utf8(bytes).map_err(|e| fail(format!("{}: {e}", path.display())))?;
    let table: toml::Table =
        toml::from_str(text).map_err(|e| fail(format!("{}: {e}", path.display())))?;
    for key in table.keys() {
        if !ADMITTED_CONFIG.contains(&key.as_str()) {
            return Err(fail(format!(
                ".pixi/config.toml: `{key}` is not supported (it can change what is \
                 installed, what runs, or which credentials are used)"
            )));
        }
    }
    Ok(())
}

pub(crate) struct Input {
    root: PathBuf,
    manifest: String,
    environment: String,
    macos_sdk: Option<crate::config::MacosSdkSelector>,
    manifest_bytes: Vec<u8>,
    lock: Option<Vec<u8>>,
    config: Option<Vec<u8>>,
    scripts: Vec<PathBuf>,
    /// The conda subdir this resolves for, when it is qualified: the host's,
    /// or a VM guest's.
    target: Option<&'static str>,
    /// Whether that system is a VM guest, whose glibc and kernel are not
    /// this host's.
    guest: bool,
}

impl Input {
    /// Parse every input as data. `strict` additionally requires the lock and
    /// checks it; fingerprinting does not, since a missing lock is an input
    /// state, not an error.
    fn load(root: &Path, strict: bool) -> Result<Self, ProviderError> {
        Self::load_with_selection(root, strict, None)
    }

    fn load_with_selection(
        root: &Path,
        strict: bool,
        override_pixi: Option<Option<&crate::config::PixiSelection>>,
    ) -> Result<Self, ProviderError> {
        let root = root.canonicalize().map_err(io(root))?;
        let (selector, environment, macos_sdk) = match override_pixi {
            Some(sel) => {
                let pixi = sel.cloned().unwrap_or_default();
                (
                    pixi.manifest,
                    pixi.environment.unwrap_or_else(|| "default".to_owned()),
                    pixi.macos_sdk,
                )
            }
            None => selection(&root)?,
        };
        let (manifest, kind) = discover(&root, selector.as_deref())?;
        let manifest_path = root.join(&manifest);
        let manifest_bytes = std::fs::read(&manifest_path).map_err(io(&manifest_path))?;
        let text = std::str::from_utf8(&manifest_bytes).map_err(|e| fail(e.to_string()))?;
        let parsed: toml::Table =
            toml::from_str(text).map_err(|e| fail(format!("{manifest}: {e}")))?;
        let table = match kind {
            Kind::PixiToml => parsed,
            Kind::Pyproject => parsed["tool"]["pixi"]
                .as_table()
                .cloned()
                .unwrap_or_default(),
        };
        let scripts = activation_scripts(&root, &table)?;
        let config_path = root.join(".pixi/config.toml");
        let config = match std::fs::read(&config_path) {
            Ok(bytes) => {
                check_project_config(&bytes, &config_path)?;
                Some(bytes)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(io(&config_path)(e)),
        };
        let lock_path = root.join("pixi.lock");
        let lock = match std::fs::read(&lock_path) {
            Ok(bytes) => Some(bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(io(&lock_path)(e)),
        };
        let input = Self {
            root,
            manifest,
            environment,
            macos_sdk,
            manifest_bytes,
            lock,
            config,
            scripts,
            target: target(),
            guest: false,
        };
        if strict {
            input.check_lock()?;
        }
        Ok(input)
    }

    fn lock(&self) -> Result<&[u8], ProviderError> {
        self.lock.as_deref().ok_or_else(|| {
            fail(format!(
                "{} has no pixi.lock; run `pixi lock` (pixi >= {QUALIFIED_VERSION}), review it and \
                 commit it — devcroft does not create or update the lock",
                self.manifest
            ))
        })
    }

    /// The hosts of every package URL in the selected environment's
    /// solution for this target: what the materialization proxy allows (C3).
    fn lock_hosts(&self) -> Result<Vec<String>, ProviderError> {
        self.hosts_of(&["conda", "pypi"])
    }

    /// The hosts of the selected solution's packages of `kinds` (`conda`,
    /// `pypi`).
    fn hosts_of(&self, kinds: &[&str]) -> Result<Vec<String>, ProviderError> {
        let target = self
            .target
            .ok_or_else(|| fail("this platform has not been qualified"))?;
        let lock: Yaml =
            serde_norway::from_slice(self.lock()?).map_err(|e| fail(format!("pixi.lock: {e}")))?;
        let mut hosts: Vec<String> = Vec::new();
        for entry in lock
            .get("environments")
            .and_then(|e| e.get(self.environment.as_str()))
            .and_then(|e| e.get("packages"))
            .and_then(|p| p.get(target))
            .and_then(Yaml::as_sequence)
            .into_iter()
            .flatten()
        {
            let Some(url) = kinds
                .iter()
                .find_map(|k| entry.get(*k).and_then(Yaml::as_str))
            else {
                continue;
            };
            let url = url.strip_prefix("git+").unwrap_or(url);
            if let Some(host) = url
                .strip_prefix("https://")
                .and_then(|rest| rest.split(['/', '?', '#']).next())
                .map(|a| {
                    a.rsplit_once(':')
                        .map_or(a, |(h, _)| h)
                        .to_ascii_lowercase()
                })
                && !host.is_empty()
                && !hosts.contains(&host)
            {
                hosts.push(host);
            }
        }
        Ok(hosts)
    }

    /// The selected solution's PyPI sources, for what the installer needs
    /// beyond the lock (C3, C5).
    fn pypi_sources(&self) -> Result<Vec<PypiSource>, ProviderError> {
        let target = self
            .target
            .ok_or_else(|| fail("this platform has not been qualified"))?;
        let lock: Yaml =
            serde_norway::from_slice(self.lock()?).map_err(|e| fail(format!("pixi.lock: {e}")))?;
        lock.get("environments")
            .and_then(|e| e.get(self.environment.as_str()))
            .and_then(|e| e.get("packages"))
            .and_then(|p| p.get(target))
            .and_then(Yaml::as_sequence)
            .into_iter()
            .flatten()
            .filter_map(|e| e.get("pypi").and_then(Yaml::as_str))
            .map(|url| pypi_source(&self.root, url))
            .collect()
    }

    /// Each package of the selected solution and how the lock pins it
    /// (C7): a Conda package, or a PyPI wheel or sdist on an index, is pinned
    /// by URL and hash (`bytes`); an in-tree or VCS dependency is built at
    /// install with a backend the lock doesn't pin (`version`).
    fn pins(&self) -> Result<Vec<(String, super::Pin)>, ProviderError> {
        let target = self
            .target
            .ok_or_else(|| fail("this platform has not been qualified"))?;
        let lock: Yaml =
            serde_norway::from_slice(self.lock()?).map_err(|e| fail(format!("pixi.lock: {e}")))?;
        // A package's name, from the lock's own record of it when there is
        // one (an in-tree dependency's URL is a path), else its file name.
        let names: BTreeMap<&str, &str> = lock
            .get("packages")
            .and_then(Yaml::as_sequence)
            .into_iter()
            .flatten()
            .filter_map(|p| {
                let url = p.get("conda").or_else(|| p.get("pypi"))?.as_str()?;
                Some((url, p.get("name")?.as_str()?))
            })
            .collect();
        let mut out = Vec::new();
        for entry in lock
            .get("environments")
            .and_then(|e| e.get(self.environment.as_str()))
            .and_then(|e| e.get("packages"))
            .and_then(|p| p.get(target))
            .and_then(Yaml::as_sequence)
            .into_iter()
            .flatten()
        {
            let (url, pin) = if let Some(url) = entry.get("conda").and_then(Yaml::as_str) {
                (url, super::Pin::Bytes)
            } else if let Some(url) = entry.get("pypi").and_then(Yaml::as_str) {
                let pin = match pypi_source(&self.root, url)? {
                    PypiSource::Https => super::Pin::Bytes,
                    PypiSource::Vcs | PypiSource::InTree => super::Pin::Version,
                };
                (url, pin)
            } else {
                continue;
            };
            let name = names
                .get(url)
                .map_or_else(|| package_name(url).to_owned(), |n| (*n).to_owned());
            out.push((name, pin));
        }
        Ok(out)
    }

    /// Everything about the lock that can be refused before pixi runs.
    fn check_lock(&self) -> Result<(), ProviderError> {
        let target = self.target.ok_or_else(|| {
            fail("this platform has not been qualified; native osx-arm64 and linux-aarch64 (glibc) are")
        })?;
        let lock: Yaml =
            serde_norway::from_slice(self.lock()?).map_err(|e| fail(format!("pixi.lock: {e}")))?;
        let version = lock.get("version").and_then(Yaml::as_i64).unwrap_or(0);
        if version != LOCK_VERSION {
            return Err(fail(format!(
                "pixi.lock format version {version} is not supported (qualified: {LOCK_VERSION}); \
                 re-lock with pixi {QUALIFIED_VERSION}"
            )));
        }
        check_virtual_packages(&lock, target, self.guest)?;
        let env = &self.environment;
        let packages = lock
            .get("environments")
            .and_then(|e| e.get(env.as_str()))
            .ok_or_else(|| {
                fail(format!(
                    "pixi.lock has no environment `{env}`; run `pixi lock`"
                ))
            })?
            .get("packages")
            .and_then(|p| p.get(target))
            .and_then(Yaml::as_sequence)
            .ok_or_else(|| {
                fail(format!(
                    "pixi.lock has no {target} solution for environment `{env}`; add the platform \
                     and run `pixi lock`"
                ))
            })?;
        let hashed: BTreeSet<&str> = lock
            .get("packages")
            .and_then(Yaml::as_sequence)
            .into_iter()
            .flatten()
            .filter(|p| {
                p.get("sha256")
                    .and_then(Yaml::as_str)
                    .is_some_and(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
            })
            .filter_map(|p| {
                p.get("conda")
                    .or_else(|| p.get("pypi"))
                    .and_then(Yaml::as_str)
            })
            .collect();
        for entry in packages {
            if let Some(url) = entry.get("pypi").and_then(Yaml::as_str) {
                // Installed confined (`add-confined-materialization` 3.2):
                // its build backend and interpreter run in the boundary.
                match pypi_source(&self.root, url)? {
                    PypiSource::Https => {
                        if !hashed.contains(url) {
                            return Err(fail(format!(
                                "{}: the lock records no SHA-256",
                                package_name(url)
                            )));
                        }
                    }
                    PypiSource::Vcs | PypiSource::InTree => {}
                }
                continue;
            }
            if let Some(source) = entry.get("conda_source") {
                return Err(fail(format!(
                    "{}: source packages are refused; building one runs its build backend",
                    yaml_text(source)
                )));
            }
            let url = entry.get("conda").and_then(Yaml::as_str).ok_or_else(|| {
                fail(format!(
                    "pixi.lock: unsupported package entry {}",
                    yaml_text(entry)
                ))
            })?;
            check_conda_url(url)?;
            if !hashed.contains(url) {
                return Err(fail(format!(
                    "{}: the lock records no SHA-256",
                    package_name(url)
                )));
            }
        }
        Ok(())
    }
}

/// Where a locked PyPI package comes from (`add-confined-materialization`
/// 3.2, C5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PypiSource {
    /// A wheel or sdist on an HTTPS index, hashed in the lock.
    Https,
    /// `git+https://`, cloned at install.
    Vcs,
    /// A path inside the project: an editable or path dependency, the
    /// project's own install included. The object then belongs to this
    /// project, which is granted read-only.
    InTree,
}

fn pypi_source(root: &Path, url: &str) -> Result<PypiSource, ProviderError> {
    let name = package_name(url);
    if let Some(rest) = url.strip_prefix("git+") {
        let Some(rest) = rest.strip_prefix("https://") else {
            return Err(fail(format!("{url}: a VCS dependency must use git+https")));
        };
        let host = rest.split(['/', '?', '#']).next().unwrap_or("");
        if host.is_empty() || host.contains('@') {
            return Err(fail(format!("{url}: a VCS URL must carry no credentials")));
        }
        return Ok(PypiSource::Vcs);
    }
    if let Some(rest) = url.strip_prefix("https://") {
        let host = rest.split(['/', '?', '#']).next().unwrap_or("");
        if host.is_empty() || host.contains('@') || url.contains('#') {
            return Err(fail(format!(
                "{name}: {url} must be HTTPS without credentials or fragments"
            )));
        }
        return Ok(PypiSource::Https);
    }
    if url.contains("://") {
        return Err(fail(format!(
            "{url}: only HTTPS, git+https and in-project paths are supported"
        )));
    }
    // A path: compared by components after resolving, so `..` or a symlink
    // can't leave the project.
    let path = root.join(url);
    let real = path
        .canonicalize()
        .map_err(|e| fail(format!("{url}: {e}")))?;
    if !real.starts_with(root) {
        return Err(fail(format!(
            "{url}: a path dependency must be inside the project"
        )));
    }
    Ok(PypiSource::InTree)
}

/// Links each of the project's top-level entries into the object, beside
/// the staged manifest, except what the object already has (the manifest,
/// the lock, `.pixi`) and devcroft's own directory. Returns the links.
fn link_project(input: &Input, object: &Path) -> Result<Vec<PathBuf>, ProviderError> {
    let mut links = Vec::new();
    for entry in std::fs::read_dir(&input.root).map_err(io(&input.root))? {
        let entry = entry.map_err(io(&input.root))?;
        let name = entry.file_name();
        let at = object.join(&name);
        if name == ".pixi" || name == ".devcroft" || at.symlink_metadata().is_ok() {
            continue;
        }
        std::os::unix::fs::symlink(entry.path(), &at).map_err(io(&at))?;
        links.push(at);
    }
    Ok(links)
}

/// After an in-tree install: an editable package's `.pth` and
/// `direct_url.json` name the object, where the build found the project
/// through [`link_project`]'s links. They are rewritten to name the project
/// itself, so a session imports from the project, as on the host.
fn point_editables_at_project(
    prefix: &Path,
    object: &Path,
    root: &Path,
) -> Result<(), ProviderError> {
    let from = object.to_string_lossy().into_owned();
    let to = root.to_string_lossy().into_owned();
    let mut stack = vec![prefix.join("lib")];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                stack.push(path);
                continue;
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !(kind.is_file() && (name.ends_with(".pth") || name == "direct_url.json")) {
                continue;
            }
            let text = std::fs::read_to_string(&path).map_err(io(&path))?;
            if text.contains(&from) {
                std::fs::write(&path, text.replace(&from, &to)).map_err(io(&path))?;
            }
        }
    }
    Ok(())
}

fn yaml_text(value: &Yaml) -> String {
    serde_norway::to_string(value)
        .map(|s| s.trim().replace('\n', " "))
        .unwrap_or_default()
}

fn package_name(url: &str) -> &str {
    url.rsplit('/').next().unwrap_or(url)
}

fn check_conda_url(url: &str) -> Result<(), ProviderError> {
    let name = package_name(url);
    let Some(rest) = url.strip_prefix("https://") else {
        return Err(fail(format!(
            "{name}: only HTTPS packages are supported (paths and other schemes are refused)"
        )));
    };
    // Any channel host (`add-confined-materialization` 3.3): the installer
    // runs confined, with no stored credential and no keychain to present,
    // and reaches only the lock's hosts. An authenticated channel is served
    // by `[[credentials.broker]]`, never by a URL that carries a credential.
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    if host.is_empty() || host.contains('@') || url.contains('#') {
        return Err(fail(format!(
            "{name}: {url} must be HTTPS without credentials or fragments"
        )));
    }
    if !(name.ends_with(".conda") || name.ends_with(".tar.bz2")) {
        return Err(fail(format!("{name}: not a binary conda package")));
    }
    Ok(())
}

/// The lock's recorded system requirements for this platform, against the host.
fn check_virtual_packages(lock: &Yaml, target: &str, guest: bool) -> Result<(), ProviderError> {
    let Some(platforms) = lock.get("platforms").and_then(Yaml::as_sequence) else {
        return Ok(());
    };
    let Some(platform) = platforms
        .iter()
        .find(|p| p.get("name").and_then(Yaml::as_str) == Some(target))
    else {
        return Ok(());
    };
    for requirement in platform
        .get("virtual-packages")
        .and_then(Yaml::as_sequence)
        .into_iter()
        .flatten()
        .filter_map(Yaml::as_str)
    {
        let (name, version) = requirement.split_once('=').unwrap_or((requirement, ""));
        let version = version.split('=').next().unwrap_or("");
        let host = match name {
            "__unix" | "__archspec" => continue,
            "__glibc" if guest => Some(GUEST_GLIBC.to_owned()),
            // pixi compares this one itself, in the guest.
            "__linux" if guest => continue,
            "__glibc" => host_glibc(),
            "__linux" => host_kernel(),
            "__osx" => host_macos(),
            other => {
                return Err(fail(format!(
                    "pixi.lock requires `{other}`, which is not a qualified host requirement \
                     (devices and drivers are never granted because a lock mentions them)"
                )));
            }
        };
        let host = host.ok_or_else(|| fail(format!("cannot read the host's {name} version")))?;
        if numeric(&host) < numeric(version) {
            return Err(fail(format!(
                "pixi.lock requires {name} >= {version}; this host has {host}"
            )));
        }
    }
    Ok(())
}

fn numeric(text: &str) -> Vec<u64> {
    text.split(['.', '-', '+'])
        .map_while(|p| p.parse().ok())
        .collect()
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn host_glibc() -> Option<String> {
    // SAFETY: returns a pointer to a static NUL-terminated string.
    let p = unsafe { libc::gnu_get_libc_version() };
    (!p.is_null()).then(|| {
        unsafe { std::ffi::CStr::from_ptr(p) }
            .to_string_lossy()
            .into_owned()
    })
}
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn host_glibc() -> Option<String> {
    None
}

#[cfg(target_os = "linux")]
fn host_kernel() -> Option<String> {
    std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .ok()
        .map(|s| s.trim().to_owned())
}
#[cfg(not(target_os = "linux"))]
fn host_kernel() -> Option<String> {
    None
}

#[cfg(target_os = "macos")]
fn host_macos() -> Option<String> {
    let mut buf = [0u8; 64];
    let mut len = buf.len();
    let name = c"kern.osproductversion";
    // SAFETY: buf and len describe a writable buffer of len bytes.
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0).then(|| {
        String::from_utf8_lossy(&buf[..len])
            .trim_end_matches('\0')
            .to_owned()
    })
}
#[cfg(not(target_os = "macos"))]
fn host_macos() -> Option<String> {
    None
}

pub(crate) fn fingerprint(root: &Path) -> Result<String, ProviderError> {
    let input = Input::load(root, false)?;
    let mut parts = vec![
        input.manifest.as_bytes().to_vec(),
        input.manifest_bytes.clone(),
        capture::optional_file_part(&input.root.join("pixi.lock")),
        capture::optional_file_part(&input.root.join(".pixi/config.toml")),
        input.environment.as_bytes().to_vec(),
        ADAPTER.as_bytes().to_vec(),
        target().unwrap_or("unqualified").as_bytes().to_vec(),
    ];
    for script in &input.scripts {
        parts.push(script.as_os_str().as_encoded_bytes().to_vec());
        parts.push(capture::optional_file_part(&input.root.join(script)));
    }
    if let Some(selector) = input.macos_sdk.as_ref().filter(|s| s.is_enabled()) {
        match discover_macos_sdk(selector) {
            Ok(sdk) => {
                parts.push(b"macos-sdk".to_vec());
                parts.push(sdk.path.into_bytes());
                parts.push(sdk.settings_sha256.into_bytes());
            }
            Err(_) => {
                parts.push(b"macos-sdk-missing".to_vec());
            }
        }
    }
    let parts: Vec<_> = parts.iter().map(Vec::as_slice).collect();
    Ok(capture::fingerprint(&parts))
}

/// What a VM-mode preparation VM installs for its Linux guest.
pub(crate) struct GuestInstall {
    /// The workspace file, relative to the project.
    pub manifest: String,
    pub environment: String,
    /// Whether the project has a `.pixi/config.toml`, already checked.
    pub config: bool,
    /// The project's own activation scripts that exist.
    pub scripts: Vec<PathBuf>,
    pub hosts: Vec<String>,
}

pub(crate) fn guest_install(
    root: &Path,
    target: &'static str,
) -> Result<GuestInstall, ProviderError> {
    let mut input = Input::load(root, false)?;
    input.target = Some(target);
    input.guest = true;
    input.check_lock()?;
    if input.macos_sdk.as_ref().is_some_and(|s| s.is_enabled()) {
        return Err(fail(
            "`env.pixi.macos_sdk` is for macOS, and a VM-mode guest is Linux",
        ));
    }
    let built: Vec<String> = input
        .pins()?
        .into_iter()
        .filter(|(_, pin)| *pin == super::Pin::Version)
        .map(|(name, _)| name)
        .collect();
    if !built.is_empty() {
        return Err(fail(format!(
            "{}: packages built at install (in-project or git dependencies) are not yet \
             supported in VM mode",
            built.join(", ")
        )));
    }
    Ok(GuestInstall {
        hosts: input.lock_hosts()?,
        scripts: input
            .scripts
            .iter()
            .filter(|s| input.root.join(s).is_file())
            .cloned()
            .collect(),
        config: input.config.is_some(),
        manifest: input.manifest,
        environment: input.environment,
    })
}

/// The environment host-side pixi runs under: built, never inherited.
fn isolated_env(store: &Path) -> Result<BTreeMap<String, String>, ProviderError> {
    let state = store.join(".state");
    let mut env = BTreeMap::from([
        ("PATH".to_owned(), capture::CANONICAL_PATH.to_owned()),
        ("PIXI_NO_CONFIG".to_owned(), "true".to_owned()),
        ("PIXI_COLOR".to_owned(), "never".to_owned()),
        ("PIXI_NO_PROGRESS".to_owned(), "true".to_owned()),
    ]);
    for (key, path) in [
        ("HOME", state.join("home")),
        ("TMPDIR", state.join("tmp")),
        ("PIXI_HOME", state.join("pixi-home")),
        ("PIXI_CACHE_DIR", store.join("cache")),
        ("RATTLER_CACHE_DIR", store.join("cache")),
    ] {
        std::fs::create_dir_all(&path).map_err(io(&path))?;
        env.insert(key.to_owned(), path.to_string_lossy().into_owned());
    }
    for key in ["HTTPS_PROXY", "HTTP_PROXY", "NO_PROXY", "SSL_CERT_FILE"] {
        if let Ok(value) = std::env::var(key) {
            env.insert(key.to_owned(), value);
        }
    }
    Ok(env)
}

/// The environment the confined installer runs under, all of it inside the
/// object: its home, pixi's own home, and the package cache, which pixi
/// hard-links into the prefix (sealing admits a link only inside the
/// object). `PATH` and `TMPDIR` are `materialize::install`'s.
fn object_env(object: &Path) -> Result<BTreeMap<String, String>, ProviderError> {
    let mut env = BTreeMap::from([
        ("PIXI_NO_CONFIG".to_owned(), "true".to_owned()),
        ("PIXI_COLOR".to_owned(), "never".to_owned()),
        ("PIXI_NO_PROGRESS".to_owned(), "true".to_owned()),
    ]);
    // The host's glibc, read here, host-side: pixi is static and probes the
    // system's libc for it, which the boundary hides, and PyPI wheel tags
    // need it (measured, task 3.2: "expected virtual package libc"). The lock
    // check already compared it with what the lock requires.
    if let Some(glibc) = host_glibc() {
        env.insert("CONDA_OVERRIDE_GLIBC".to_owned(), glibc);
    }
    for (key, path) in [
        ("HOME", object.join(".state/home")),
        ("PIXI_HOME", object.join(".state/pixi-home")),
        ("PIXI_CACHE_DIR", object.join(".cache")),
        ("RATTLER_CACHE_DIR", object.join(".cache")),
    ] {
        std::fs::create_dir_all(&path).map_err(io(&path))?;
        env.insert(key.to_owned(), path.to_string_lossy().into_owned());
    }
    Ok(env)
}

fn run(
    binary: &Path,
    args: &[&str],
    cwd: &Path,
    env: &BTreeMap<String, String>,
) -> Result<Vec<u8>, ProviderError> {
    let output = Command::new(binary)
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .envs(env)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| fail(format!("starting pixi: {e}")))?;
    if !output.status.success() {
        // The last lines name what pixi refused (a stale lock, a download
        // failure); proxy credentials never reach pixi's own output here,
        // since only the forwarded names cross and pixi does not echo them.
        let stderr = String::from_utf8_lossy(&output.stderr);
        let tail: Vec<_> = stderr.lines().rev().take(6).collect();
        let tail: Vec<_> = tail.into_iter().rev().collect();
        return Err(fail(format!(
            "pixi {} failed ({}): {}",
            args.first().unwrap_or(&""),
            output.status,
            tail.join(" | ")
        )));
    }
    Ok(output.stdout)
}

fn pixi_binary() -> Result<PathBuf, ProviderError> {
    crate::paths::resolve_on_path("pixi").ok_or(ProviderError::MissingBinary {
        provider: "pixi",
        hint: "install pixi (https://pixi.sh) and run devcroft doctor",
    })
}

/// `pixi --version` against the qualified release; one warning when newer.
fn checked_version(binary: &Path, store: &Path) -> Result<String, ProviderError> {
    let env = isolated_env(store)?;
    let scratch = store.join(".state");
    let out = String::from_utf8(run(binary, &["--version"], &scratch, &env)?)
        .map_err(|e| fail(e.to_string()))?;
    let found = artifacts::release(PROVIDER, &out)?;
    let qualified = artifacts::release(PROVIDER, QUALIFIED_VERSION)?;
    if found < qualified {
        return Err(fail(format!(
            "requires pixi >= {QUALIFIED_VERSION}; found {}",
            out.trim()
        )));
    }
    if found > qualified {
        eprintln!(
            "devcroft: warning: {} is newer than the qualified pixi {QUALIFIED_VERSION}",
            out.trim()
        );
    }
    Ok(out.trim().to_owned())
}

/// Replace every staging path that is not inside the prefix with the
/// project root, and let the sandbox's own `PATH` follow the prefix's.
fn rewrite_hook(
    text: &str,
    object: &Path,
    root: &Path,
    installer_path: &str,
) -> Result<String, ProviderError> {
    let staging = object.to_string_lossy();
    let keep = format!("{staging}/.pixi/");
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(staging.as_ref()) {
        out.push_str(&rest[..at]);
        let tail = &rest[at..];
        if tail.starts_with(&keep) {
            out.push_str(&staging);
        } else {
            out.push_str(&root.to_string_lossy());
        }
        rest = &tail[staging.len()..];
    }
    out.push_str(rest);
    let host_tail = format!(":{installer_path}\"");
    let out = out
        .lines()
        .map(|line| {
            if line.starts_with("export PATH=") {
                line.replace(&host_tail, ":${PATH}\"")
            } else {
                line.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    let residue: Vec<_> = out
        .lines()
        .filter(|l| l.contains(staging.as_ref()) && !l.contains(&keep))
        .collect();
    if !residue.is_empty() {
        return Err(fail(format!(
            "activation still names the staging directory after rewriting: {}",
            residue.join(" | ")
        )));
    }
    Ok(out)
}

/// Keep one placeholder in the staging workspace for each activation script
/// that exists in the project: pixi leaves a missing script out of the hook,
/// and the rewritten hook sources the project's real file.
fn sync_script_placeholders(input: &Input, object: &Path) -> Result<(), ProviderError> {
    let record = object.join(".devcroft-scripts");
    if let Ok(previous) = std::fs::read_to_string(&record) {
        for line in previous.lines().filter(|l| !l.is_empty()) {
            let _ = std::fs::remove_file(object.join(line));
        }
    }
    let mut placed = vec![];
    for script in &input.scripts {
        if input.root.join(script).is_file() {
            let at = object.join(script);
            if let Some(parent) = at.parent() {
                std::fs::create_dir_all(parent).map_err(io(parent))?;
            }
            std::fs::write(&at, b"").map_err(io(&at))?;
            placed.push(script.to_string_lossy().into_owned());
        }
    }
    std::fs::write(&record, placed.join("\n")).map_err(io(&record))
}

pub(crate) fn resolve(
    root: &Path,
    materialization: Option<&super::Materialization<'_>>,
) -> Result<Resolution, ProviderError> {
    resolve_inner(root, materialization, None)
}

pub(crate) fn resolve_effective(
    root: &Path,
    materialization: Option<&super::Materialization<'_>>,
    effective_pixi: Option<&crate::config::PixiSelection>,
) -> Result<Resolution, ProviderError> {
    resolve_inner(root, materialization, Some(effective_pixi))
}

fn resolve_inner(
    root: &Path,
    materialization: Option<&super::Materialization<'_>>,
    override_pixi: Option<Option<&crate::config::PixiSelection>>,
) -> Result<Resolution, ProviderError> {
    let input = Input::load_with_selection(root, true, override_pixi)?;
    let resolved_sdk = match input.macos_sdk.as_ref().filter(|s| s.is_enabled()) {
        Some(selector) => {
            if !cfg!(target_os = "macos") {
                return Err(fail(
                    "`env.pixi.macos_sdk` is only supported on macOS hosts",
                ));
            }
            Some(discover_macos_sdk(selector)?)
        }
        None => None,
    };
    let target = target().expect("checked by check_lock");
    // The file the policy grants: never the directory a `PATH` entry
    // links from.
    let binary = pixi_binary()?
        .canonicalize()
        .map_err(|e| fail(e.to_string()))?;
    let store = artifacts::root(PROVIDER)?;
    let _lease = artifacts::lease(PROVIDER)?;
    let version = checked_version(&binary, &store)?;
    let Some(ctx) = materialization else {
        return Err(fail("pixi resolves only at `devcroft up`"));
    };

    let lock = input.lock()?;
    let sources = input.pypi_sources()?;
    // Degraded, so said once, with the reason and the fallback (C7).
    let version_only: Vec<String> = input
        .pins()?
        .into_iter()
        .filter(|(_, pin)| *pin == super::Pin::Version)
        .map(|(name, _)| name)
        .collect();
    if !version_only.is_empty() {
        eprintln!(
            "devcroft: warning: pixi packages pinned by version only: {} (built at install, \
             with a build backend pixi.lock doesn't pin; fallback: the installed object is \
             reused until the lock or the project changes, or `devcroft up --recreate`)",
            version_only.join(", ")
        );
    }
    // C5: an object that references the project's files belongs to it.
    let in_tree = sources.contains(&PypiSource::InTree);
    let root_part = if in_tree {
        input.root.to_string_lossy().into_owned()
    } else {
        String::new()
    };
    let mut hash = Sha256::new();
    for part in [
        ADAPTER.as_bytes(),
        input.manifest.as_bytes(),
        &input.manifest_bytes,
        lock,
        input.config.as_deref().unwrap_or(b"\0no-config"),
        input.environment.as_bytes(),
        target.as_bytes(),
        version.as_bytes(),
        root_part.as_bytes(),
    ] {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part);
    }
    let id: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    let object = store.join(&id);
    let object_lock = artifacts::lock(&store.join(format!(".{id}.lock")), true)?;
    let receipt = object.join(artifacts::RECEIPT);
    let prefix = object.join(".pixi/envs").join(&input.environment);
    let manifest_arg = object.join(&input.manifest);
    let manifest_arg = manifest_arg.to_string_lossy().into_owned();
    // C6: a brokered Conda channel is reached through its broker's endpoint,
    // as a pixi mirror of the channel's host, never through a CONNECT tunnel,
    // which carries no credential. The lock's URLs and hashes are unchanged
    // (task 3.5). A PyPI index has no measured setting yet, so a brokered
    // one is refused by name.
    let brokers = crate::lifecycle::materialize::needed_brokers(ctx.brokers, &input.lock_hosts()?);
    let pypi_hosts = input.hosts_of(&["pypi"])?;
    if let Some(b) = brokers.iter().find(|b| pypi_hosts.contains(&b.host)) {
        return Err(fail(format!(
            "credentials.broker (`{}`): `{}` serves PyPI packages in this lock, and pixi has \
             no measured setting that sends a PyPI index through a broker's endpoint",
            b.env, b.host
        )));
    }
    // The route accepts a request only with the session token in the
    // broker's header, a `Bearer ` prefix stripped (measured, task 3.5;
    // `nono-proxy`'s `validate_phantom_token`). pixi sends a header only from
    // its auth file, as `Authorization: Bearer <token>`, so that is the one
    // broker shape it can use: `header = "authorization"`, no placeholder.
    if let Some(b) = brokers
        .iter()
        .find(|b| !b.header.eq_ignore_ascii_case("authorization") || b.placeholder.is_some())
    {
        return Err(fail(format!(
            "credentials.broker (`{}`): pixi presents a credential to a mirror only as \
             `Authorization: Bearer <token>`, so a broker for `{}` needs \
             `header = \"authorization\"` and no `placeholder`",
            b.env, b.host
        )));
    }
    // The staged configuration: the project's own, plus a mirror per broker.
    let mut config = input.config.clone().unwrap_or_default();
    if !brokers.is_empty() {
        config.extend_from_slice(b"\n[mirrors]\n");
        for (i, b) in brokers.iter().enumerate() {
            config.extend_from_slice(
                format!(
                    "\"https://{}\" = [\"{}\"]\n",
                    b.host,
                    crate::lifecycle::materialize::broker_placeholder(i)
                )
                .as_bytes(),
            );
        }
    }
    let config_path = object.join(".pixi/config.toml");
    // rattler's auth file: the endpoint's host, with the token the route
    // accepts. One endpoint host serves every broker, since routes differ by
    // path, so one entry carries the first broker's token: the proxy issues
    // one token per run.
    let auth_path = object.join(".state/broker-auth.json");
    let templates: Vec<PathBuf> = if brokers.is_empty() {
        Vec::new()
    } else {
        vec![config_path.clone(), auth_path.clone()]
    };
    let grants = crate::policy::MaterializationGrants {
        provider: PROVIDER,
        staging: object.to_string_lossy().into_owned(),
        temp: store
            .join(format!(".{id}.tmp"))
            .to_string_lossy()
            .into_owned(),
        inputs: Vec::new(),
        installer: binary.to_string_lossy().into_owned(),
        runtime: None,
        host_libraries: artifacts::installer_libraries(PROVIDER, &binary)?,
        // Measured (task 3.1, pixi 0.84.2): linking a Mach-O file re-signs it
        // with this, by absolute path, and the install fails without it.
        host_files: if cfg!(target_os = "macos") {
            vec!["/usr/bin/codesign".to_owned()]
        } else {
            Vec::new()
        },
        trust_store: Vec::new(),
        project_read: in_tree.then(|| input.root.to_string_lossy().into_owned()),
        lock_hosts: input.lock_hosts()?,
        // Measured (`evidence/confined-install-macos-arm64.json`): building
        // an editable, path or sdist package fetches its build backend from
        // the index, which the lock doesn't pin.
        backend_hosts: if sources
            .iter()
            .any(|s| matches!(s, PypiSource::InTree | PypiSource::Vcs))
        {
            vec![
                ("pypi", "pypi.org".to_owned()),
                ("pypi", "files.pythonhosted.org".to_owned()),
            ]
        } else {
            Vec::new()
        },
        broker_hosts: brokers.iter().map(|b| b.host.clone()).collect(),
        keychain: crate::policy::KeychainDenial::All,
    };
    let installer = |args: &[&str], stdout: Option<PathBuf>| -> Result<_, ProviderError> {
        Ok(crate::lifecycle::Installer {
            program: binary.clone(),
            args: args.iter().map(|a| (*a).to_owned()).collect(),
            env: {
                let mut env = object_env(&object)?;
                if !brokers.is_empty() {
                    env.insert(
                        "RATTLER_AUTH_FILE".to_owned(),
                        auth_path.to_string_lossy().into_owned(),
                    );
                }
                env
            },
            stdout,
        })
    };
    if !receipt.exists() {
        if object.exists() {
            artifacts::remove_object(&object).map_err(io(&object))?;
        }
        std::fs::create_dir_all(&object).map_err(io(&object))?;
        let installed = (|| {
            let staged_manifest = object.join(&input.manifest);
            if let Some(parent) = staged_manifest.parent() {
                std::fs::create_dir_all(parent).map_err(io(parent))?;
            }
            std::fs::write(&staged_manifest, &input.manifest_bytes)
                .map_err(io(&staged_manifest))?;
            std::fs::write(object.join("pixi.lock"), lock).map_err(io(&object))?;
            let mut inputs = vec![
                (staged_manifest.clone(), input.manifest_bytes.as_slice()),
                (object.join("pixi.lock"), lock),
            ];
            if !brokers.is_empty() {
                std::fs::create_dir_all(object.join(".state")).map_err(io(&object))?;
                let entry = format!(
                    "{{\"BearerToken\":\"{}\"}}",
                    crate::lifecycle::materialize::broker_token_placeholder(0)
                );
                std::fs::write(
                    &auth_path,
                    format!("{{\"127.0.0.1\":{entry},\"*.127.0.0.1\":{entry}}}"),
                )
                .map_err(io(&auth_path))?;
            }
            if input.config.is_some() || !brokers.is_empty() {
                std::fs::create_dir_all(object.join(".pixi")).map_err(io(&object))?;
                std::fs::write(&config_path, &config).map_err(io(&config_path))?;
                inputs.push((config_path.clone(), config.as_slice()));
            }
            // C5: pixi resolves an in-tree path (`path = "."`) against the
            // manifest, which is the copy in the object. The project's own
            // entries are linked beside it for the build, which reads them
            // through the project's read-only grant, and unlinked after.
            let links = if in_tree {
                link_project(&input, &object)?
            } else {
                Vec::new()
            };
            let installed = crate::lifecycle::materialize::install(
                ctx,
                grants.clone(),
                installer(
                    &[
                        "install",
                        "--locked",
                        "--environment",
                        &input.environment,
                        "--manifest-path",
                        &manifest_arg,
                    ],
                    None,
                )?,
                &input.root,
                &brokers,
                &templates,
            );
            for link in &links {
                let _ = std::fs::remove_file(link);
            }
            let policy = installed?;
            if in_tree {
                point_editables_at_project(&prefix, &object, &input.root)?;
            }
            artifacts::seal(
                &artifacts::Seal {
                    provider: PROVIDER,
                    object: &object,
                    content: &prefix,
                    inputs: &inputs,
                    policy: &policy,
                },
                &object_lock,
            )
            .map(|_| ())
        })();
        if installed.is_err() {
            let _ = artifacts::remove_object(&object);
        }
        installed?;
    } else if std::fs::read(&receipt).map_err(io(&receipt))?
        != artifacts::installed_digest(PROVIDER, &prefix)?.as_bytes()
    {
        return Err(fail(format!(
            "object {id} failed its content digest; remove its consumers and recreate it"
        )));
    }

    // The hook text depends on which project scripts exist, so it is
    // emitted on every `up`, confined like the install and under the same
    // policy, into the object's root (the prefix stays sealed).
    sync_script_placeholders(&input, &object)?;
    let hook_file = object.join(".devcroft-hook.sh");
    crate::lifecycle::materialize::install(
        ctx,
        grants,
        installer(
            &[
                "shell-hook",
                "--shell",
                "bash",
                "--as-is",
                "--no-completions",
                "--change-ps1",
                "false",
                "--environment",
                &input.environment,
                "--manifest-path",
                &manifest_arg,
            ],
            Some(hook_file.clone()),
        )?,
        &input.root,
        &brokers,
        &templates,
    )?;
    let hook = String::from_utf8(std::fs::read(&hook_file).map_err(io(&hook_file))?)
        .map_err(|e| fail(e.to_string()))?;
    let hook = rewrite_hook(
        &hook,
        &object,
        &input.root,
        &crate::lifecycle::materialize::runtime_path(&object).to_string_lossy(),
    )?;
    let mut activation = format!(
        "cd {}\n{hook}\nunset PIXI_EXE\n",
        shell_quote(&input.root.to_string_lossy())
    );
    if let Some(sdk) = &resolved_sdk {
        let quoted = shell_quote(&sdk.path);
        activation.push_str(&format!(
            "if [ -z \"${{SDKROOT:-}}\" ]; then export SDKROOT={quoted}; fi\n\
             if [ -z \"${{CONDA_BUILD_SYSROOT:-}}\" ]; then export CONDA_BUILD_SYSROOT={quoted}; fi\n"
        ));
    }

    let bin = prefix.join("bin");
    let mut grants = vec![prefix.to_string_lossy().into_owned()];
    let prefix_shell = ["sh", "bash"]
        .iter()
        .map(|s| bin.join(s))
        .filter_map(|p| p.canonicalize().ok())
        .find(|p| p.starts_with(&prefix) && p.is_file());
    // The prefix's own shell, linked as `sh` so a `bash`-only prefix still
    // supplies one by that name. A prefix without either gets the host's
    // from the common runtime layer (`crate::runtime::layer`,
    // `add-own-userland` 3.3), which used to be a private copy here.
    let shell_dir = object.join("shell");
    let link = shell_dir.join("sh");
    match &prefix_shell {
        Some(shell) => {
            std::fs::create_dir_all(&shell_dir).map_err(io(&shell_dir))?;
            if std::fs::read_link(&link).ok().as_deref() != Some(shell.as_path()) {
                let _ = std::fs::remove_file(&link);
                std::os::unix::fs::symlink(shell, &link).map_err(io(&link))?;
            }
            grants.push(shell_dir.to_string_lossy().into_owned());
        }
        // A link left by an earlier resolution would still be found on `PATH`.
        None => {
            let _ = std::fs::remove_file(&link);
        }
    }
    let (runtime, unmet) = runtime_grants(&prefix)?;
    grants.extend(runtime);
    grants.sort();
    grants.dedup();
    if !unmet.is_empty() {
        eprintln!(
            "devcroft: warning: host libraries outside the qualified inventory are not granted, \
             so loading these fails inside the sandbox: {}",
            describe_unmet(&unmet)
        );
    }
    let env = BTreeMap::from([(
        "PATH".to_owned(),
        match prefix_shell {
            Some(_) => format!("{}:{}", bin.display(), shell_dir.display()),
            None => bin.display().to_string(),
        },
    )]);
    Ok(Resolution {
        env,
        unset: vec![],
        read_only_grants: grants,
        activation_script: Some(activation),
        services: ServiceSupport::Unsupported,
        ran_activation_hook: false,
    })
}

fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// `lib/libtk8.6.dylib needs AppKit, Carbon; bin/x needs libX11.so.6`.
fn describe_unmet(unmet: &Unmet) -> String {
    let mut by_exe: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for (exe, lib) in unmet {
        let short = lib
            .strip_prefix("/System/Library/Frameworks/")
            .and_then(|f| f.split(".framework/").next())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                Path::new(lib)
                    .file_name()
                    .map_or_else(|| lib.clone(), |n| n.to_string_lossy().into_owned())
            });
        by_exe.entry(exe).or_default().push(short);
    }
    by_exe
        .into_iter()
        .map(|(exe, libs)| format!("{exe} needs {}", libs.join(", ")))
        .collect::<Vec<_>>()
        .join("; ")
}

/// `(executable, library)` pairs the inventory does not carry.
type Unmet = BTreeSet<(String, String)>;

/// The host libraries the prefix's `bin/` executables need, read from their
/// headers: granted when the profile's inventory carries them, otherwise
/// returned as `(executable, library)` for one warning.
fn runtime_grants(prefix: &Path) -> Result<(Vec<String>, Unmet), ProviderError> {
    // Every file in the prefix by name: a library found through an rpath
    // (perl's `@rpath/libperl.dylib` lives under `lib/perl5/.../CORE`) is
    // inside the prefix wherever it sits, so it needs no host grant.
    let mut by_name: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    let mut stack = vec![prefix.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir)
            .map_err(io(&dir))?
            .filter_map(Result::ok)
        {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                stack.push(entry.path());
            } else {
                by_name
                    .entry(entry.file_name().to_string_lossy().into_owned())
                    .or_default()
                    .push(entry.path());
            }
        }
    }
    let lib = prefix.join("lib");
    let mut queue: Vec<PathBuf> = std::fs::read_dir(prefix.join("bin"))
        .map_err(io(prefix))?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter_map(|p| p.canonicalize().ok())
        .filter(|p| p.starts_with(prefix) && p.is_file())
        .filter(|p| std::fs::metadata(p).is_ok_and(|m| m.permissions().mode() & 0o111 != 0))
        .collect();
    let mut grants = BTreeSet::new();
    let mut unmet = BTreeSet::new();
    let mut seen = BTreeSet::new();
    while let Some(binary) = queue.pop() {
        if !seen.insert(binary.clone()) {
            continue;
        }
        for needed in artifacts::header_dependencies(PROVIDER, &binary)? {
            // Inside the prefix: @rpath/@loader_path names and bare sonames.
            let base = Path::new(&needed)
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            let relative = needed.starts_with('@') || !needed.starts_with('/');
            if relative && !base.is_empty() {
                let mut candidates = by_name.get(&base).cloned().unwrap_or_default();
                // The conventional location first, when several share a name.
                candidates.sort_by_key(|p| !p.starts_with(&lib));
                if let Some(real) = candidates
                    .iter()
                    .filter_map(|p| p.canonicalize().ok())
                    .find(|p| p.starts_with(prefix))
                {
                    queue.push(real);
                    continue;
                }
            }
            if needed.starts_with(&*prefix.to_string_lossy()) {
                if let Ok(real) = Path::new(&needed).canonicalize() {
                    queue.push(real);
                }
                continue;
            }
            match inventory(&needed, &base) {
                Some((grant, follow)) => {
                    grants.extend(grant);
                    if let Some(follow) = follow {
                        queue.push(follow);
                    }
                }
                None => {
                    let exe = binary
                        .strip_prefix(prefix)
                        .unwrap_or(&binary)
                        .to_string_lossy()
                        .into_owned();
                    unmet.insert((exe, needed.clone()));
                }
            }
        }
    }
    Ok((grants.into_iter().collect(), unmet))
}

/// The qualified host runtime: the grant a library needs (none when the
/// baseline already covers it), and the host file to read for its own needs;
/// `None` when the profile does not carry it.
type Covered = (Option<String>, Option<PathBuf>);

#[cfg(target_os = "linux")]
fn inventory(needed: &str, base: &str) -> Option<Covered> {
    const GLIBC: &[&str] = &[
        "ld-linux-aarch64.so.1",
        "libc.so.6",
        "libm.so.6",
        "libdl.so.2",
        "libpthread.so.0",
        "libutil.so.1",
        "librt.so.1",
        "libresolv.so.2",
        // The host shells' own needs (bash).
        "libtinfo.so.6",
    ];
    if !GLIBC.contains(&base) {
        return None;
    }
    let candidate = if needed.starts_with('/') {
        PathBuf::from(needed)
    } else {
        [
            "/lib/aarch64-linux-gnu",
            "/usr/lib/aarch64-linux-gnu",
            "/lib",
            "/usr/lib",
        ]
        .iter()
        .map(|d| Path::new(d).join(base))
        .find(|p| p.is_file())?
    };
    let real = candidate.canonicalize().ok()?;
    Some((Some(real.to_string_lossy().into_owned()), Some(real)))
}

/// macOS: system libraries and frameworks live in the dyld shared cache, and
/// the baseline already grants `/usr/lib` and `/System/Library` (measured:
/// `policy --render` attributes both to `baseline`). Nothing to add, nothing
/// to warn about; anything else outside the prefix is not carried.
#[cfg(target_os = "macos")]
fn inventory(needed: &str, _base: &str) -> Option<Covered> {
    (needed.starts_with("/usr/lib/") || needed.starts_with("/System/Library/"))
        .then_some((None, None))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn inventory(_needed: &str, _base: &str) -> Option<Covered> {
    None
}

/// Each package of the pixi project at `root` and how its lock pins it, read
/// from the project's files alone: what `status` and `policy --render` show.
pub fn pins(root: &Path) -> Result<Vec<(String, super::Pin)>, ProviderError> {
    Input::load(root, true)?.pins()
}

/// Read-only diagnostics for `doctor`: installs nothing, runs only
/// `pixi --version` under the isolated environment.
pub fn diagnose(root: &Path) -> Result<String, ProviderError> {
    let input = Input::load(root, true)?;
    let binary = pixi_binary()?;
    let store = artifacts::root(PROVIDER)?;
    let version = checked_version(&binary, &store)?;
    fn size(path: &Path) -> u64 {
        std::fs::read_dir(path)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .map(|e| match e.file_type() {
                Ok(t) if t.is_dir() => size(&e.path()),
                Ok(t) if t.is_file() => e.metadata().map_or(0, |m| m.len()),
                _ => 0,
            })
            .sum()
    }
    let sdk_note = match input.macos_sdk.as_ref().filter(|s| s.is_enabled()) {
        Some(_selector) if !cfg!(target_os = "macos") => {
            "; macOS SDK unsupported on non-macOS host".to_owned()
        }
        Some(selector) => match discover_macos_sdk(selector) {
            Ok(sdk) => {
                let short_sha = &sdk.settings_sha256[..sdk.settings_sha256.len().min(12)];
                format!("; macOS SDK {} at {} ({short_sha})", sdk.version, sdk.path)
            }
            Err(e) => format!("; macOS SDK error: {e}"),
        },
        None => String::new(),
    };
    Ok(format!(
        "{version}; {} environment `{}` on {}, Conda and PyPI packages from any HTTPS channel, \
         installed confined; store {} bytes; `pixi run` is unavailable inside the sandbox, so \
         tasks are not runnable by name{sdk_note}",
        input.manifest,
        input.environment,
        target().unwrap_or("unqualified"),
        size(&store)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct Fixture(PathBuf);
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const MANIFEST: &str = "[workspace]\nname = \"t\"\nchannels = [\"conda-forge\"]\nplatforms = [\"osx-arm64\", \"linux-aarch64\"]\n\n[dependencies]\nzlib = \"*\"\n\n[activation]\nscripts = [\"a.sh\"]\n\n[target.linux-aarch64.activation]\nscripts = [\"t.sh\"]\n\n[feature.f.activation]\nscripts = [\"f.sh\"]\n";

    fn lock_with(entries: &str) -> String {
        let t = target().unwrap_or("osx-arm64");
        format!(
            "version: 7\nplatforms:\n- name: {t}\n  virtual-packages:\n  - __unix=0\nenvironments:\n  default:\n    channels:\n    - url: https://conda.anaconda.org/conda-forge/\n    packages:\n      {t}:\n{entries}packages:\n- conda: https://conda.anaconda.org/conda-forge/{t}/zlib-1.3.2-h0_0.conda\n  sha256: {}\n  md5: {}\n",
            "ab".repeat(32),
            "cd".repeat(16)
        )
    }

    fn zlib_entry() -> String {
        let t = target().unwrap_or("osx-arm64");
        format!("      - conda: https://conda.anaconda.org/conda-forge/{t}/zlib-1.3.2-h0_0.conda\n")
    }

    fn fixture(devcroft_extra: &str) -> Fixture {
        let path = std::env::temp_dir().join(format!(
            "devcroft-pixi-input-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(
            path.join("devcroft.toml"),
            format!("[sandbox]\nname = \"t\"\n[env]\nprovider = \"pixi\"\n{devcroft_extra}"),
        )
        .unwrap();
        std::fs::write(path.join("pixi.toml"), MANIFEST).unwrap();
        std::fs::write(path.join("pixi.lock"), lock_with(&zlib_entry())).unwrap();
        Fixture(path.canonicalize().unwrap())
    }

    fn refusal(f: &Fixture) -> String {
        match Input::load(&f.0, true) {
            Ok(_) => panic!("expected a refusal"),
            Err(e) => e.to_string(),
        }
    }

    #[test]
    fn a_conda_only_lock_on_a_public_host_is_accepted() {
        if target().is_none() {
            return;
        }
        let f = fixture("");
        let input = Input::load(&f.0, true).unwrap();
        assert_eq!(input.environment, "default");
        assert_eq!(input.manifest, "pixi.toml");
        let scripts: Vec<_> = input
            .scripts
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        assert_eq!(scripts, ["a.sh", "t.sh", "f.sh"]);
    }

    #[test]
    fn pypi_source_private_hosts_and_unknown_versions_are_refused_before_pixi_runs() {
        if target().is_none() {
            return;
        }
        let t = target().unwrap();
        for (entries, needle) in [
            (
                format!(
                    "{}      - pypi: https://files.pythonhosted.org/packages/x/six-1.16.0-py2.py3-none-any.whl\n",
                    zlib_entry()
                ),
                "six-1.16.0-py2.py3-none-any.whl: the lock records no SHA-256",
            ),
            (
                format!("{}      - conda_source: mypkg[abc] @ .\n", zlib_entry()),
                "source packages are refused",
            ),
            (
                format!(
                    "      - conda: https://user:pw@conda.anaconda.org/c/{t}/zlib-1.3.2-h0_0.conda\n"
                ),
                "without credentials or fragments",
            ),
            (
                format!(
                    "      - conda: https://conda.anaconda.org/c/{t}/zlib-1.3.2-h0_0.conda#x\n"
                ),
                "without credentials or fragments",
            ),
            (
                "      - conda: ./local/zlib-1.3.2-h0_0.conda\n".to_owned(),
                "only HTTPS packages are supported",
            ),
        ] {
            let f = fixture("");
            std::fs::write(f.0.join("pixi.lock"), lock_with(&entries)).unwrap();
            let error = refusal(&f);
            assert!(error.contains(needle), "{needle}: {error}");
        }
        let f = fixture("");
        let raw = std::fs::read_to_string(f.0.join("pixi.lock")).unwrap();
        std::fs::write(
            f.0.join("pixi.lock"),
            raw.replace("version: 7", "version: 6"),
        )
        .unwrap();
        assert!(refusal(&f).contains("format version 6"));
        std::fs::remove_file(f.0.join("pixi.lock")).unwrap();
        let error = refusal(&f);
        assert!(
            error.contains("has no pixi.lock") && error.contains("pixi lock"),
            "{error}"
        );
    }

    #[test]
    fn a_lock_without_the_selected_environment_or_platform_is_refused() {
        if target().is_none() {
            return;
        }
        let f = fixture("[env.pixi]\nenvironment = \"dev\"\n");
        assert!(refusal(&f).contains("no environment `dev`"));
        let f = fixture("");
        let raw = std::fs::read_to_string(f.0.join("pixi.lock")).unwrap();
        let t = target().unwrap();
        std::fs::write(
            f.0.join("pixi.lock"),
            raw.replacen(&format!("      {t}:"), "      win-64:", 1),
        )
        .unwrap();
        assert!(refusal(&f).contains(&format!("no {t} solution")));
    }

    #[test]
    fn unadmitted_project_config_and_device_requirements_are_refused_by_name() {
        if target().is_none() {
            return;
        }
        for (config, key) in [
            ("tls-no-verify = true\n", "tls-no-verify"),
            ("detached-environments = true\n", "detached-environments"),
            (
                "[mirrors]\n\"https://conda.anaconda.org\" = [\"https://m\"]\n",
                "mirrors",
            ),
        ] {
            let f = fixture("");
            std::fs::create_dir(f.0.join(".pixi")).unwrap();
            std::fs::write(f.0.join(".pixi/config.toml"), config).unwrap();
            let error = refusal(&f);
            assert!(error.contains(&format!("`{key}`")), "{key}: {error}");
        }
        let f = fixture("");
        std::fs::create_dir(f.0.join(".pixi")).unwrap();
        std::fs::write(f.0.join(".pixi/config.toml"), "concurrency.downloads = 4\n").unwrap();
        assert!(Input::load(&f.0, true).is_ok());
        let f = fixture("");
        let raw = std::fs::read_to_string(f.0.join("pixi.lock")).unwrap();
        std::fs::write(
            f.0.join("pixi.lock"),
            raw.replace("  - __unix=0", "  - __cuda=12.0"),
        )
        .unwrap();
        assert!(refusal(&f).contains("`__cuda`"));
        let f = fixture("");
        let req = if cfg!(target_os = "macos") {
            "__osx=99.0"
        } else {
            "__glibc=99.0"
        };
        let raw = std::fs::read_to_string(f.0.join("pixi.lock")).unwrap();
        std::fs::write(
            f.0.join("pixi.lock"),
            raw.replace("  - __unix=0", &format!("  - {req}")),
        )
        .unwrap();
        assert!(refusal(&f).contains(">= 99.0"));
    }

    #[test]
    fn workspace_discovery_and_selectors() {
        let f = fixture("");
        std::fs::write(
            f.0.join("pyproject.toml"),
            "[project]\nname = \"x\"\n[tool.pixi.workspace]\nchannels = []\n",
        )
        .unwrap();
        assert!(
            Input::load(&f.0, false)
                .err()
                .unwrap()
                .to_string()
                .contains("both pixi.toml and pyproject.toml")
        );
        let f = fixture("[env.pixi]\nmanifest = \"pyproject.toml\"\n");
        std::fs::write(f.0.join("pyproject.toml"), "[project]\nname = \"x\"\n").unwrap();
        assert!(
            Input::load(&f.0, false)
                .err()
                .unwrap()
                .to_string()
                .contains("no [tool.pixi]")
        );
        let f = fixture("[env.pixi]\nmanifest = \"pixi.toml\"\n");
        std::fs::write(
            f.0.join("pyproject.toml"),
            "[project]\nname = \"x\"\n[tool.pixi.workspace]\n",
        )
        .unwrap();
        assert_eq!(Input::load(&f.0, false).unwrap().manifest, "pixi.toml");
        let f = fixture("");
        std::fs::remove_file(f.0.join("pixi.toml")).unwrap();
        std::fs::write(f.0.join("pyproject.toml"), "[project]\nname = \"x\"\n[tool.pixi.workspace]\n[tool.pixi.activation]\nscripts = [\"p.sh\"]\n").unwrap();
        let input = Input::load(&f.0, false).unwrap();
        assert_eq!(input.manifest, "pyproject.toml");
        assert_eq!(input.scripts, [PathBuf::from("p.sh")]);
        let f = fixture("");
        std::fs::write(
            f.0.join("pixi.toml"),
            MANIFEST.replace("\"a.sh\"", "\"../out.sh\""),
        )
        .unwrap();
        assert!(
            Input::load(&f.0, false)
                .err()
                .unwrap()
                .to_string()
                .contains("relative path inside the project")
        );
    }

    #[test]
    fn fingerprint_covers_scripts_config_environment_and_a_missing_lock() {
        let f = fixture("");
        std::fs::write(f.0.join("a.sh"), "export A=1\n").unwrap();
        let base = fingerprint(&f.0).unwrap();
        std::fs::write(f.0.join("a.sh"), "export A=2\n").unwrap();
        let edited = fingerprint(&f.0).unwrap();
        assert_ne!(base, edited);
        std::fs::remove_file(f.0.join("a.sh")).unwrap();
        let deleted = fingerprint(&f.0).unwrap();
        assert_ne!(edited, deleted);
        std::fs::create_dir(f.0.join(".pixi")).unwrap();
        std::fs::write(f.0.join(".pixi/config.toml"), "concurrency.downloads = 2\n").unwrap();
        let configured = fingerprint(&f.0).unwrap();
        assert_ne!(deleted, configured);
        std::fs::remove_file(f.0.join("pixi.lock")).unwrap();
        assert_ne!(configured, fingerprint(&f.0).unwrap());
        let g = fixture("[env.pixi]\nenvironment = \"dev\"\n");
        let h = fixture("");
        assert_ne!(fingerprint(&g.0).unwrap(), fingerprint(&h.0).unwrap());
    }

    /// Design P4 against the hook shape Group 0 recorded.
    #[test]
    fn the_hook_rewrite_moves_project_paths_and_keeps_the_prefix() {
        let object = Path::new("/s/pixi/aaaa");
        let root = Path::new("/home/u/proj");
        let hook = format!(
            "export PATH=\"/s/pixi/aaaa/.pixi/envs/default/bin:{}\"\n\
             export CONDA_PREFIX=/s/pixi/aaaa/.pixi/envs/default\n\
             export PIXI_PROJECT_ROOT=/s/pixi/aaaa\n\
             export PIXI_PROJECT_MANIFEST=/s/pixi/aaaa/pixi.toml\n\
             . /s/pixi/aaaa/.pixi/envs/default/etc/conda/activate.d/x.sh\n\
             . /s/pixi/aaaa/scripts/a.sh\n",
            "/s/pixi/.aaaa.runtime/runtime"
        );
        let out = rewrite_hook(&hook, object, root, "/s/pixi/.aaaa.runtime/runtime").unwrap();
        assert!(
            out.contains("export PATH=\"/s/pixi/aaaa/.pixi/envs/default/bin:${PATH}\""),
            "{out}"
        );
        assert!(out.contains("export CONDA_PREFIX=/s/pixi/aaaa/.pixi/envs/default"));
        assert!(out.contains("export PIXI_PROJECT_ROOT=/home/u/proj\n"));
        assert!(out.contains("export PIXI_PROJECT_MANIFEST=/home/u/proj/pixi.toml"));
        assert!(out.contains(". /s/pixi/aaaa/.pixi/envs/default/etc/conda/activate.d/x.sh"));
        assert!(out.contains(". /home/u/proj/scripts/a.sh"));
    }

    #[test]
    fn unmet_libraries_are_grouped_per_executable() {
        let unmet = Unmet::from([
            (
                "lib/libtk8.6.dylib".to_owned(),
                "/System/Library/Frameworks/AppKit.framework/Versions/C/AppKit".to_owned(),
            ),
            (
                "lib/libtk8.6.dylib".to_owned(),
                "/System/Library/Frameworks/Carbon.framework/Versions/A/Carbon".to_owned(),
            ),
            ("bin/wish8.6".to_owned(), "libX11.so.6".to_owned()),
        ]);
        assert_eq!(
            describe_unmet(&unmet),
            "bin/wish8.6 needs libX11.so.6; lib/libtk8.6.dylib needs AppKit, Carbon"
        );
    }

    #[test]
    fn isolated_env_is_an_allowlist() {
        let f = fixture("");
        let env = isolated_env(&f.0.join("store")).unwrap();
        let forwarded = ["HTTPS_PROXY", "HTTP_PROXY", "NO_PROXY", "SSL_CERT_FILE"];
        for key in env.keys() {
            assert!(
                ["PATH", "HOME", "TMPDIR"].contains(&key.as_str())
                    || key.starts_with("PIXI_")
                    || key == "RATTLER_CACHE_DIR"
                    || forwarded.contains(&key.as_str()),
                "unexpected {key}"
            );
        }
        assert_eq!(env["PIXI_NO_CONFIG"], "true");
        assert!(!env.contains_key("PIXI_ENVIRONMENT_NAME"));
        assert_ne!(env["HOME"], std::env::var("HOME").unwrap_or_default());
        assert!(env["HOME"].starts_with(&*f.0.join("store").to_string_lossy()));
    }

    /// 3.3: a channel on any HTTPS host is admitted, and that host is what
    /// the materialization proxy allows; post-link scripts may be enabled,
    /// since they run confined.
    #[test]
    fn any_https_channel_and_post_link_scripts_are_admitted() {
        if target().is_none() {
            return;
        }
        let f = fixture("");
        let raw = std::fs::read_to_string(f.0.join("pixi.lock")).unwrap();
        std::fs::write(
            f.0.join("pixi.lock"),
            raw.replace("https://conda.anaconda.org/", "https://mirror.example.org/"),
        )
        .unwrap();
        std::fs::create_dir(f.0.join(".pixi")).unwrap();
        std::fs::write(
            f.0.join(".pixi/config.toml"),
            "run-post-link-scripts = \"insecure\"\n",
        )
        .unwrap();
        let input = Input::load(&f.0, true).unwrap();
        assert_eq!(input.lock_hosts().unwrap(), ["mirror.example.org"]);
    }

    /// 3.4: Conda packages and hashed wheels are `bytes`; the project's own
    /// editable install is `version`, named by the lock's record of it.
    #[test]
    fn pin_levels_follow_the_package_source() {
        if target().is_none() {
            return;
        }
        let f = fixture("");
        let t = target().unwrap();
        let raw = std::fs::read_to_string(f.0.join("pixi.lock")).unwrap();
        let lock = raw.replacen(
            &format!("      {t}:\n"),
            &format!("      {t}:\n      - pypi: ./\n"),
            1,
        ) + "- pypi: ./\n  name: proj\n";
        std::fs::write(f.0.join("pixi.lock"), lock).unwrap();
        let pins = pins(&f.0).unwrap();
        assert!(
            pins.contains(&("proj".to_owned(), crate::provider::Pin::Version)),
            "{pins:?}"
        );
        assert!(
            pins.iter()
                .any(|(n, p)| n.starts_with("zlib") && *p == crate::provider::Pin::Bytes),
            "{pins:?}"
        );
    }

    fn write_synthetic_sdk(sdks_dir: &Path, name: &str, version: &str) -> PathBuf {
        let sdk = sdks_dir.join(name);
        std::fs::create_dir_all(&sdk).unwrap();
        std::fs::write(
            sdk.join("SDKSettings.json"),
            format!("{{\"Version\":\"{version}\"}}"),
        )
        .unwrap();
        sdk
    }

    #[test]
    fn macos_sdk_discovery_prefers_symlink_default_and_matches_versions() {
        let dir = fixture("");
        let sdks = dir.0.join("SDKs");
        let sdk14 = write_synthetic_sdk(&sdks, "MacOSX14.5.sdk", "14.5");
        let sdk15_2 = write_synthetic_sdk(&sdks, "MacOSX15.2.sdk", "15.2");
        let _sdk15_5 = write_synthetic_sdk(&sdks, "MacOSX15.5.sdk", "15.5");
        std::os::unix::fs::symlink(&sdk15_2, sdks.join("MacOSX.sdk")).unwrap();

        let roots = vec![sdks.clone()];
        let default =
            discover_macos_sdk_in(&roots, &crate::config::MacosSdkSelector::Default).unwrap();
        assert_eq!(default.version, "15.2");
        assert_eq!(
            Path::new(&default.path),
            sdk15_2.canonicalize().unwrap().as_path()
        );

        let exact_14 = discover_macos_sdk_in(
            &roots,
            &crate::config::MacosSdkSelector::Version("14.5".to_owned()),
        )
        .unwrap();
        assert_eq!(exact_14.version, "14.5");
        assert_eq!(
            Path::new(&exact_14.path),
            sdk14.canonicalize().unwrap().as_path()
        );

        let prefix_15 = discover_macos_sdk_in(
            &roots,
            &crate::config::MacosSdkSelector::Version("15".to_owned()),
        )
        .unwrap();
        assert_eq!(prefix_15.version, "15.5");

        let err = discover_macos_sdk_in(
            &roots,
            &crate::config::MacosSdkSelector::Version("99.0".to_owned()),
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("99.0") && err.contains("14.5") && err.contains("15.5"),
            "{err}"
        );
    }

    #[test]
    fn macos_sdk_discovery_rejects_non_sdks_parent_and_escaping_settings() {
        let dir = fixture("");
        let wrong_parent = dir.0.join("NotSDKs");
        write_synthetic_sdk(&wrong_parent, "MacOSX15.5.sdk", "15.5");
        assert!(
            inspect_macos_sdk_dir(&wrong_parent.join("MacOSX15.5.sdk")).is_none(),
            "parent dir not named SDKs must be rejected"
        );

        let sdks = dir.0.join("SDKs");
        let sdk = sdks.join("MacOSX15.5.sdk");
        std::fs::create_dir_all(&sdk).unwrap();
        let outside_json = dir.0.join("outside.json");
        std::fs::write(&outside_json, "{\"Version\":\"15.5\"}").unwrap();
        std::os::unix::fs::symlink(&outside_json, sdk.join("SDKSettings.json")).unwrap();
        assert!(
            inspect_macos_sdk_dir(&sdk).is_none(),
            "SDKSettings.json symlink escaping .sdk must be rejected"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn pixi_fingerprint_changes_with_macos_sdk_setting_and_host_sdk() {
        if !Path::new("/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk").exists() {
            return;
        }
        let f = fixture("[env.pixi]\nmacos_sdk = false\n");
        let fp_disabled = fingerprint(&f.0).unwrap();

        let base_toml = std::fs::read_to_string(f.0.join(crate::config::MANIFEST_FILE_NAME))
            .unwrap()
            .replace("macos_sdk = false", "macos_sdk = true");
        std::fs::write(f.0.join(crate::config::MANIFEST_FILE_NAME), base_toml).unwrap();
        let fp_enabled = fingerprint(&f.0).unwrap();
        assert_ne!(fp_disabled, fp_enabled);
    }
}
