//! Locked, tools-only mise materialization. Original project code is parsed as
//! data; its environment script is handed to confined provisioning.
//!
//! `mise install --locked` and `mise env --json` run confined
//! (`add-confined-materialization` C1, `lifecycle::materialize`): the
//! installer writes only its object, reaches only the lock's hosts, and
//! never sees the caller's home. Host-side, mise runs only `--version`,
//! with an empty configuration.
use super::{ProviderError, Resolution, ServiceSupport, artifacts, capture};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use toml::Value;

pub(crate) const ADAPTER: &str = "mise-confined-2";
pub(crate) const QUALIFIED_VERSION: &str = "2026.11.9";

/// Read-only project diagnostics. Tool installation and activation are never
/// invoked; version discovery runs against an empty temporary configuration.
pub fn diagnose(root: &Path) -> Result<String, ProviderError> {
    let input = Input::load(root, false)?;
    let binary = crate::paths::resolve_on_path("mise").ok_or(ProviderError::MissingBinary {
        provider: "mise",
        hint: "install mise and run devcroft doctor",
    })?;
    let scratch = std::env::temp_dir().join(format!(
        "devcroft-mise-doctor-{}-{:x}",
        std::process::id(),
        rand::random::<u64>()
    ));
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&scratch)
        .map_err(|e| fail(e.to_string()))?;
    let env = isolated_env(&scratch)?;
    let output = run(&binary, &["--version"], &scratch, &env);
    let _ = std::fs::remove_dir_all(&scratch);
    let output = String::from_utf8(output?).map_err(|e| fail(e.to_string()))?;
    if version(&output)? < version(QUALIFIED_VERSION)? {
        return Err(fail(format!(
            "requires mise >= {QUALIFIED_VERSION}; found {}",
            output.trim()
        )));
    }
    if target() == "unqualified" {
        return Err(fail(format!(
            "this host ({}-{}) is not a qualified target; native ARM64 macOS and glibc Linux \
             are (add-confined-materialization C8)",
            std::env::consts::OS,
            std::env::consts::ARCH
        )));
    }
    fn size(root: &Path) -> u64 {
        std::fs::read_dir(root)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .map(|e| {
                if e.file_type().is_ok_and(|t| t.is_dir()) {
                    size(&e.path())
                } else {
                    e.metadata().map_or(0, |m| m.len())
                }
            })
            .sum()
    }
    let store = store_root()?;
    // Never the host's `/bin/sh`: a sandbox's shell is a tool's `sh` when the
    // environment installs one, else devcroft's runtime shell, which
    // `status` and `policy --render` name once `up` has resolved it.
    Ok(format!(
        "{}; {} locked tool(s), {}, installed confined; shell: the environment's `sh` if a \
         tool installs one, else devcroft's runtime shell, never the host's; store {} bytes; \
         `mise run` is unavailable inside the sandbox, so [tasks] are not runnable by name",
        output.trim(),
        input.tools.len(),
        target(),
        size(&store)
    ))
}

fn fail(message: impl Into<String>) -> ProviderError {
    ProviderError::ResolutionFailed(format!("mise: {}", message.into()))
}

fn read(path: &Path) -> Result<Vec<u8>, ProviderError> {
    std::fs::read(path).map_err(|e| fail(format!("{}: {e}", path.display())))
}

pub(crate) fn target() -> &'static str {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "macos-arm64",
        ("linux", "aarch64") => "linux-arm64",
        // Locks for x64 have been measured; runtime qualification has not.
        _ => "unqualified",
    }
}

pub(crate) fn manifest_path(root: &Path) -> Result<PathBuf, ProviderError> {
    let paths: Vec<_> = ["mise.toml", ".mise.toml"]
        .iter()
        .map(|p| root.join(p))
        .filter(|p| p.exists())
        .collect();
    match paths.as_slice() {
        [path] => Ok(path.clone()),
        [] => Err(fail(
            "missing mise.toml or .mise.toml; initialize and lock the project with mise",
        )),
        _ => Err(fail(
            "both mise.toml and .mise.toml exist; select a single root definition",
        )),
    }
}

/// Refuse the finite discovery surface of the qualified CLI, including early
/// miserc settings, without following project directory symlinks out of scope.
fn check_other_config(root: &Path, chosen: &Path) -> Result<(), ProviderError> {
    fn walk(dir: &Path, depth: usize, chosen: &Path) -> Result<(), ProviderError> {
        if depth > 4 || !dir.exists() {
            return Ok(());
        }
        for entry in std::fs::read_dir(dir).map_err(|e| fail(e.to_string()))? {
            let entry = entry.map_err(|e| fail(e.to_string()))?;
            let path = entry.path();
            if path == chosen {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if entry.file_type().map_err(|e| fail(e.to_string()))?.is_dir() {
                walk(&path, depth + 1, chosen)?;
            } else if name.ends_with(".toml") || name == ".tool-versions" {
                return Err(fail(format!(
                    "unsupported configuration location {}",
                    path.display()
                )));
            }
        }
        Ok(())
    }
    for entry in std::fs::read_dir(root).map_err(|e| fail(e.to_string()))? {
        let path = entry.map_err(|e| fail(e.to_string()))?.path();
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if path != chosen
            && (name == ".tool-versions"
                || ((name.starts_with("mise.")
                    || name.starts_with(".mise.")
                    || name.starts_with(".miserc."))
                    && name.ends_with(".toml")))
        {
            return Err(fail(format!(
                "unsupported configuration location {}",
                path.display()
            )));
        }
    }
    for dir in [".config/mise", ".mise", "mise"] {
        walk(&root.join(dir), 0, chosen)?;
    }
    for name in [
        ".config/mise.toml",
        ".config/mise.local.toml",
        ".config/miserc.toml",
    ] {
        if root.join(name).exists() {
            return Err(fail(format!("unsupported configuration location {name}")));
        }
    }
    // .config/mise.<env>.toml and .config/mise.<env>.local.toml.
    if root.join(".config").is_dir() {
        for entry in std::fs::read_dir(root.join(".config")).map_err(|e| fail(e.to_string()))? {
            let path = entry.map_err(|e| fail(e.to_string()))?.path();
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            if name.starts_with("mise.") && name.ends_with(".toml") {
                return Err(fail(format!(
                    "unsupported configuration location {}",
                    path.display()
                )));
            }
        }
    }
    Ok(())
}

pub(crate) struct Input {
    pub definition: PathBuf,
    pub tools: toml::Table,
    pub lock: Vec<u8>,
    pub activation: String,
    pub files: Vec<PathBuf>,
    pub min_version: Option<String>,
    /// The lines of `activation` that run a project script (`_.source`).
    pub sourced: Vec<String>,
    /// The lock platform this resolves for: the host's, or a VM guest's.
    pub target: &'static str,
}

impl Input {
    pub fn load(root: &Path, skip_hooks: bool) -> Result<Self, ProviderError> {
        Self::load_inner(root, skip_hooks, true, target())
    }

    fn load_inner(
        root: &Path,
        skip_hooks: bool,
        strict: bool,
        target: &'static str,
    ) -> Result<Self, ProviderError> {
        let root = root.canonicalize().map_err(|e| fail(e.to_string()))?;
        let definition = manifest_path(&root)?;
        check_other_config(&root, &definition)?;
        let raw = read(&definition)?;
        let text = std::str::from_utf8(&raw).map_err(|e| fail(e.to_string()))?;
        let value: toml::Table =
            toml::from_str(text).map_err(|e| fail(format!("{}: {e}", definition.display())))?;
        for (key, val) in &value {
            match key.as_str() {
                "tools" | "env" | "min_version" | "tasks" | "task_config" | "vars" => {}
                "daemons" if skip_hooks => {}
                "daemons" => {
                    return Err(fail(
                        "[daemons]: services are not yet supported; see add-mise-daemons",
                    ));
                }
                "settings" => {
                    let settings = val
                        .as_table()
                        .ok_or_else(|| fail("settings must be a table"))?;
                    for (key, value) in settings {
                        if !["experimental", "lockfile", "locked"].contains(&key.as_str()) {
                            return Err(fail(format!("unsupported settings.{key}")));
                        }
                        let enabled = value
                            .as_bool()
                            .ok_or_else(|| fail(format!("settings.{key} must be boolean")))?;
                        if key != "experimental" && !enabled {
                            return Err(fail(format!(
                                "settings.{key} cannot disable strict locks"
                            )));
                        }
                    }
                }
                _ => return Err(fail(format!("unsupported [{key}]"))),
            }
        }
        let tools = value
            .get("tools")
            .and_then(Value::as_table)
            .cloned()
            .ok_or_else(|| fail("[tools] must be a table"))?;
        if tools.is_empty() {
            return Err(fail("[tools] is empty"));
        }
        for (name, value) in &tools {
            // Any backend, core or a bare registry name; the lock says which
            // (`add-confined-materialization` 2.2). Only the name's shape is
            // checked here.
            if name.is_empty()
                || name.ends_with(':')
                || !name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_.:/@+".contains(&c))
            {
                return Err(fail(format!("tool {name}: invalid tool name")));
            }
            no_template(name, &format!("tools.{name}"))?;
            let http = name.starts_with("http:");
            match value {
                Value::String(version) if !http => no_template(version, &format!("tools.{name}"))?,
                Value::Table(options) => {
                    let required: &[&str] = if http {
                        &["version", "url"]
                    } else {
                        &["version"]
                    };
                    for key in options.keys() {
                        if !required.contains(&key.as_str())
                            && !["postinstall", "install_env"].contains(&key.as_str())
                        {
                            return Err(fail(format!("unsupported tools.{name}.{key}")));
                        }
                    }
                    for key in required.iter().chain(&["postinstall"]) {
                        let Some(value) = options.get(*key) else {
                            if *key == "postinstall" {
                                continue;
                            }
                            return Err(fail(format!("tools.{name}.{key} must be a string")));
                        };
                        let text = value
                            .as_str()
                            .ok_or_else(|| fail(format!("tools.{name}.{key} must be a string")))?;
                        no_template(text, &format!("tools.{name}.{key}"))?;
                    }
                    if let Some(env) = options.get("install_env") {
                        install_env(&root, name, env)?;
                    }
                    if http {
                        let url = options["url"].as_str().unwrap();
                        if !https_without_credentials(url) {
                            return Err(fail(format!(
                                "tools.{name}.url requires HTTPS without credentials or fragments"
                            )));
                        }
                    }
                }
                _ if http => {
                    return Err(fail(format!(
                        "tools.{name} requires version and literal url"
                    )));
                }
                _ => {
                    return Err(fail(format!(
                        "tools.{name} must be a version string or a table with `version`"
                    )));
                }
            }
        }
        let mut files = vec![];
        let mut sourced = vec![];
        let activation = environment(text, &root, &mut files, &mut sourced)?;
        let min_version = value
            .get("min_version")
            .map(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| fail("min_version must be a string"))
            })
            .transpose()?;
        let lock = if strict {
            let path = root.join("mise.lock");
            if !path.is_file() {
                // devcroft never creates or updates a lock: an unlocked
                // install would resolve versions and URLs at `up` time.
                return Err(fail(format!(
                    "{} has no mise.lock; run `mise lock` (mise >= {QUALIFIED_VERSION}) on this \
                     platform, review the checksums and commit it — devcroft does not create \
                     or update the lock",
                    definition.display()
                )));
            }
            read(&path)?
        } else {
            std::fs::read(root.join("mise.lock")).unwrap_or_default()
        };
        let input = Self {
            definition,
            tools,
            lock,
            activation,
            files,
            min_version,
            sourced,
            target,
        };
        if strict {
            input.check_lock()?;
        }
        Ok(input)
    }

    /// The version `tool` requests: its string, or its table's `version`.
    fn request(&self, tool: &str) -> &str {
        match &self.tools[tool] {
            Value::String(version) => version,
            other => other["version"].as_str().unwrap_or_default(),
        }
    }

    /// Each selected tool's one lock entry, checked: its backend, and for
    /// this target every URL HTTPS without credentials or fragments, with a
    /// checksum beside a download URL. `http:` tools also keep their
    /// declared URL. A backend that records no platform entry pins only the
    /// version (C7, classified in 2.4).
    fn locked(&self) -> Result<Vec<Locked>, ProviderError> {
        let lock: Value =
            toml::from_str(std::str::from_utf8(&self.lock).map_err(|e| fail(e.to_string()))?)
                .map_err(|e| fail(format!("mise.lock: {e}")))?;
        let format = lock
            .get("lockfile_version")
            .and_then(Value::as_integer)
            .unwrap_or(0);
        if !(2..=4).contains(&format) {
            return Err(fail(format!(
                "unsupported mise.lock format {format}; run mise lock with {QUALIFIED_VERSION}"
            )));
        }
        let mut out = Vec::new();
        for (tool, options) in &self.tools {
            let entries = lock
                .get("tools")
                .and_then(|v| v.get(tool))
                .and_then(Value::as_array)
                .ok_or_else(|| fail(format!("mise.lock: {tool} is missing; run mise lock")))?;
            let request = self.request(tool);
            let matches: Vec<_> = entries
                .iter()
                .filter(|e| {
                    e.get("specifiers")
                        .and_then(Value::as_array)
                        .is_some_and(|a| a.iter().any(|v| v.as_str() == Some(request)))
                })
                .collect();
            if matches.len() != 1 {
                return Err(fail(format!(
                    "mise.lock: {tool}: expected one entry for {request}; run mise lock"
                )));
            }
            let entry = matches[0];
            let backend = entry
                .get("backend")
                .and_then(Value::as_str)
                .ok_or_else(|| fail(format!("mise.lock: {tool} names no backend")))?;
            // A name with a backend prefix is that backend; a core or bare
            // registry name is whatever the lock resolved it to.
            if tool.contains(':') && backend != tool {
                return Err(fail(format!("mise.lock: {tool} backend does not match")));
            }
            let platform = entry.get(format!("platforms.{}", self.target));
            let mut urls = Vec::new();
            if let Some(platform) = platform {
                for key in ["url", "url_api"] {
                    if let Some(url) = platform.get(key).and_then(Value::as_str) {
                        if !https_without_credentials(url) {
                            return Err(fail(format!(
                                "mise.lock: {tool}: {key} {url} must be HTTPS without \
                                 credentials or fragments"
                            )));
                        }
                        urls.push(url.to_owned());
                    }
                }
                if platform.get("url").is_some() {
                    let checksum = platform
                        .get("checksum")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let valid = checksum.split_once(':').is_some_and(|(algo, hex)| {
                        let len = match algo {
                            "sha256" | "blake3" => 64,
                            "sha512" => 128,
                            _ => return false,
                        };
                        hex.len() == len && hex.bytes().all(|b| b.is_ascii_hexdigit())
                    });
                    if !valid {
                        return Err(fail(format!(
                            "mise.lock: {tool}: {} needs a checksum beside its URL",
                            self.target
                        )));
                    }
                }
            }
            if tool.starts_with("http:") {
                let declared = options.get("url").and_then(Value::as_str);
                if platform.is_none() {
                    return Err(fail(format!(
                        "mise.lock: {tool}: missing platform {}",
                        self.target
                    )));
                }
                if platform.and_then(|p| p.get("url")).and_then(Value::as_str) != declared {
                    return Err(fail(format!(
                        "mise.lock: {tool}: URL differs from tools declaration"
                    )));
                }
            }
            let mut sidecars = Vec::new();
            for (key, value) in entry.as_table().into_iter().flatten() {
                if let (Some(path), Some(digest)) = (
                    value.get("path").and_then(Value::as_str),
                    value.get("digest").and_then(Value::as_str),
                ) {
                    sidecars.push(sidecar(&self.root(), tool, key, path, digest)?);
                }
            }
            // `bytes` when this target's artifact is pinned by URL and
            // checksum; `version` when the lock records only the version and
            // the installer resolves what it downloads (C7). Measured to
            // agree with every row of `evidence/lock-pins-mise-*.json`.
            let pin = match platform {
                Some(p) if p.get("url").is_some() && p.get("checksum").is_some() => Pin::Bytes,
                _ => Pin::Version,
            };
            out.push(Locked {
                tool: tool.clone(),
                pin,
                backend: backend.to_owned(),
                urls,
                sidecars,
            });
        }
        Ok(out)
    }

    fn check_lock(&self) -> Result<(), ProviderError> {
        self.locked().map(|_| ())
    }

    fn root(&self) -> PathBuf {
        self.definition
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default()
    }
}

/// One selected tool's lock entry, as checked.
pub(crate) struct Locked {
    pub tool: String,
    pub pin: Pin,
    pub backend: String,
    /// This target's `url` and `url_api`, when the lock records them.
    pub urls: Vec<String>,
    pub sidecars: Vec<Sidecar>,
}

/// How strongly the lock pins a tool (`add-confined-materialization` C7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pin {
    /// URL and checksum for what is installed: the artifact guarantee.
    Bytes,
    /// The version only; the installer resolves its dependencies.
    Version,
}

impl Pin {
    pub fn as_str(self) -> &'static str {
        match self {
            Pin::Bytes => "bytes",
            Pin::Version => "version",
        }
    }
}

/// Each selected tool of the mise project at `root` and how its lock pins
/// it, read from the project's files alone: what `status` and
/// `policy --render` show.
pub fn pins(root: &Path) -> Result<Vec<(String, Pin)>, ProviderError> {
    Ok(Input::load(root, true)?
        .locked()?
        .into_iter()
        .map(|l| (l.tool, l.pin))
        .collect())
}

/// A lock sidecar a backend records beside its entry, such as `npm:`'s
/// `aube = { path, digest }`: a directory in the project, whose lockfile's
/// SHA-256 the lock records. Staged into the object byte for byte.
pub(crate) struct Sidecar {
    /// Relative to the project root, as the lock writes it.
    pub path: PathBuf,
    /// Every regular file in it, relative to it, with its bytes.
    pub files: Vec<(PathBuf, Vec<u8>)>,
}

fn sidecar(
    root: &Path,
    tool: &str,
    key: &str,
    path: &str,
    digest: &str,
) -> Result<Sidecar, ProviderError> {
    let relative = project_path(root, path)
        .map_err(|e| fail(format!("mise.lock: {tool}.{key}: {e}")))?
        .strip_prefix(root)
        .map(Path::to_path_buf)
        .map_err(|_| {
            fail(format!(
                "mise.lock: {tool}.{key}: {path} is outside the project"
            ))
        })?;
    let dir = root.join(&relative);
    let mut files = Vec::new();
    let mut stack = vec![PathBuf::new()];
    while let Some(sub) = stack.pop() {
        for entry in std::fs::read_dir(dir.join(&sub)).map_err(|e| {
            fail(format!(
                "mise.lock: {tool}.{key}: {}: {e}; run mise lock",
                dir.join(&sub).display()
            ))
        })? {
            let entry = entry.map_err(|e| fail(e.to_string()))?;
            let kind = entry.file_type().map_err(|e| fail(e.to_string()))?;
            let name = sub.join(entry.file_name());
            if kind.is_dir() {
                stack.push(name);
            } else if kind.is_file() {
                files.push((name.clone(), read(&dir.join(&name))?));
            } else {
                return Err(fail(format!(
                    "mise.lock: {tool}.{key}: {} is not a regular file",
                    dir.join(&name).display()
                )));
            }
        }
    }
    files.sort();
    let Some(hex) = digest.strip_prefix("sha256:") else {
        return Err(fail(format!(
            "mise.lock: {tool}.{key}: unsupported digest {digest}"
        )));
    };
    // The digest is of the sidecar's lockfile, one of its files.
    let matched = files.iter().any(|(_, bytes)| {
        let sum: String = Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        sum.eq_ignore_ascii_case(hex)
    });
    if !matched {
        return Err(fail(format!(
            "mise.lock: {tool}.{key}: no file in {path} has the recorded digest; run mise lock"
        )));
    }
    Ok(Sidecar {
        path: relative,
        files,
    })
}

/// Variables and values that turn off TLS verification, refused in a
/// tool's `install_env` (`add-confined-materialization` 2.3).
const TLS_OFF: &[&str] = &[
    "NODE_TLS_REJECT_UNAUTHORIZED",
    "GIT_SSL_NO_VERIFY",
    "PYTHONHTTPSVERIFY",
    "CURL_INSECURE",
    "PIP_TRUSTED_HOST",
    "UV_INSECURE_HOST",
    "CARGO_HTTP_CHECK_REVOKE",
    "NPM_CONFIG_STRICT_SSL",
    "YARN_ENABLE_STRICT_SSL",
    "GOINSECURE",
    "GONOSUMDB",
    "GONOSUMCHECK",
    "GOFLAGS",
];

/// A tool's `install_env`, passed to its install, which runs confined: a
/// variable that names a credential, turns off TLS verification or points
/// at an absolute path outside the project is refused by name.
fn install_env(root: &Path, tool: &str, env: &Value) -> Result<(), ProviderError> {
    let table = env
        .as_table()
        .ok_or_else(|| fail(format!("tools.{tool}.install_env must be a table")))?;
    for (key, value) in table {
        let at = format!("tools.{tool}.install_env.{key}");
        env_name(key)?;
        let value = value
            .as_str()
            .ok_or_else(|| fail(format!("{at} must be a string")))?;
        no_template(value, &at)?;
        if crate::lifecycle::materialize::credential(key, value) {
            return Err(fail(format!(
                "{at} names a credential, which an installer is never handed; serve the \
                 host through [[credentials.broker]] instead"
            )));
        }
        let upper = key.to_ascii_uppercase();
        if TLS_OFF.contains(&upper.as_str())
            || upper.contains("INSECURE")
            || upper.contains("NO_VERIFY")
            || upper.contains("SKIP_VERIFY")
        {
            return Err(fail(format!(
                "{at} can turn off TLS verification, which a locked install never does"
            )));
        }
        for word in value.split([' ', ':', '=', ',']) {
            if word.starts_with('/') && !Path::new(word).starts_with(root) {
                return Err(fail(format!(
                    "{at} names {word}, outside the project; an install sees only its object \
                     and the project's inputs"
                )));
            }
        }
    }
    Ok(())
}

/// `https://` with no userinfo and no fragment.
fn https_without_credentials(url: &str) -> bool {
    url.strip_prefix("https://").is_some_and(|rest| {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        !authority.is_empty() && !authority.contains('@') && !url.contains('#')
    })
}

fn no_template(text: &str, key: &str) -> Result<(), ProviderError> {
    if text.contains("{{") || text.contains("{%") || text.contains("{#") {
        return Err(fail(format!("unsupported template in {key}")));
    }
    Ok(())
}

fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

fn env_name(name: &str) -> Result<(), ProviderError> {
    if name.is_empty()
        || name.as_bytes()[0].is_ascii_digit()
        || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Err(fail(format!("invalid environment variable {name}")));
    }
    Ok(())
}

fn project_path(root: &Path, text: &str) -> Result<PathBuf, ProviderError> {
    let path = root.join(text);
    // For staleness a missing file still has an identity. Existing ancestors
    // must stay inside the project even when a leaf does not yet exist.
    let mut ancestor = path.as_path();
    while !ancestor.exists() {
        ancestor = ancestor
            .parent()
            .ok_or_else(|| fail("invalid project path"))?;
    }
    if !ancestor
        .canonicalize()
        .map_err(|e| fail(e.to_string()))?
        .starts_with(root)
        || path
            .components()
            .any(|c| c == std::path::Component::ParentDir)
    {
        return Err(fail(format!("path {} escapes the project", path.display())));
    }
    Ok(path)
}

fn environment(
    text: &str,
    root: &Path,
    files: &mut Vec<PathBuf>,
    sourced: &mut Vec<String>,
) -> Result<String, ProviderError> {
    let doc = toml_edit::Document::parse(text).map_err(|e| fail(e.to_string()))?;
    let Some(env) = doc.get("env") else {
        return Ok(String::new());
    };
    let env = env
        .as_table_like()
        .ok_or_else(|| fail("env must be a table"))?;
    let mut ordered = vec![];
    for (key, item) in env.iter() {
        if key == "_" {
            let table = item
                .as_table_like()
                .ok_or_else(|| fail("env._ must be a table"))?;
            for (directive, value) in table.iter() {
                ordered.push((
                    value.span().map_or(usize::MAX, |s| s.start),
                    format!("_.{directive}"),
                    value,
                ));
            }
        } else {
            ordered.push((
                item.span().map_or(usize::MAX, |s| s.start),
                key.to_owned(),
                item,
            ));
        }
    }
    ordered.sort_by_key(|(start, _, _)| *start);
    let mut script = String::new();
    for (_, key, item) in ordered {
        let raw = item.to_string();
        let value: Value = if item.is_table() {
            Value::Table(toml::from_str(&raw).map_err(|e| fail(format!("env.{key}: {e}")))?)
        } else {
            toml::from_str::<toml::Table>(&format!("value = {raw}"))
                .map_err(|e| fail(format!("env.{key}: {e}")))?
                .remove("value")
                .unwrap()
        };
        let expand = |text: &str| -> Result<String, ProviderError> {
            let text = text
                .replace("{{config_root}}", &root.to_string_lossy())
                .replace("{{ config_root }}", &root.to_string_lossy());
            no_template(&text, &format!("env.{key}"))?;
            Ok(text)
        };
        if key.starts_with("_.") {
            let values: Vec<_> = match &value {
                Value::String(s) => vec![s.as_str()],
                Value::Array(a) => a
                    .iter()
                    .map(|v| {
                        v.as_str()
                            .ok_or_else(|| fail(format!("env.{key} must name paths")))
                    })
                    .collect::<Result<_, _>>()?,
                _ => return Err(fail(format!("unsupported env.{key}"))),
            };
            for text in values {
                let path = project_path(root, &expand(text)?)?;
                match key.as_str() {
                    "_.path" => script.push_str(&format!(
                        "export PATH={}:\"$PATH\"\n",
                        quote(&path.to_string_lossy())
                    )),
                    "_.source" => {
                        files.push(path.clone());
                        let line = format!(". {}\n", quote(&path.to_string_lossy()));
                        script.push_str(&line);
                        sourced.push(line);
                    }
                    "_.file" => {
                        // mise reads JSON, YAML and TOML here as well. Parsing
                        // those as dotenv would change their meaning silently.
                        if path.extension().is_some_and(|e| {
                            ["json", "yaml", "yml", "toml"]
                                .contains(&e.to_string_lossy().to_ascii_lowercase().as_str())
                        }) {
                            return Err(fail(format!(
                                "env._.file {}: only dotenv files are supported",
                                path.display()
                            )));
                        }
                        files.push(path.clone());
                        // Missing inputs remain fingerprintable; resolution reports
                        // the missing dotenv before any mise subprocess.
                        if let Ok(body) = std::fs::read_to_string(&path) {
                            for line in body
                                .lines()
                                .map(str::trim)
                                .filter(|s| !s.is_empty() && !s.starts_with('#'))
                            {
                                let (name, value) = line
                                    .strip_prefix("export ")
                                    .unwrap_or(line)
                                    .split_once('=')
                                    .ok_or_else(|| {
                                        fail(format!(
                                            "{}: invalid dotenv assignment",
                                            path.display()
                                        ))
                                    })?;
                                let name = name.trim();
                                env_name(name)?;
                                let value = value.trim();
                                let value = if value.len() >= 2
                                    && ((value.starts_with('\'') && value.ends_with('\''))
                                        || (value.starts_with('"') && value.ends_with('"')))
                                {
                                    &value[1..value.len() - 1]
                                } else {
                                    value
                                };
                                if value.contains(['$', '`', '\\']) {
                                    return Err(fail(format!(
                                        "{}: dotenv expansion/escapes are not supported",
                                        path.display()
                                    )));
                                }
                                script.push_str(&format!("export {name}={}\n", quote(value)));
                            }
                        }
                    }
                    _ => return Err(fail(format!("unsupported env.{key}"))),
                }
            }
        } else {
            env_name(&key)?;
            let scalar = if let Value::Table(table) = &value {
                for field in table.keys() {
                    if !["value", "tools"].contains(&field.as_str()) {
                        return Err(fail(format!("unsupported env.{key}.{field}")));
                    }
                }
                if let Some(tools) = table.get("tools")
                    && tools.as_bool().is_none()
                {
                    return Err(fail(format!("env.{key}.tools must be boolean")));
                }
                table
                    .get("value")
                    .ok_or_else(|| fail(format!("env.{key}.value is missing")))?
            } else {
                &value
            };
            if scalar == &Value::Boolean(false) {
                script.push_str(&format!("unset {key}\n"));
            } else {
                let text = match scalar {
                    Value::String(s) => expand(s)?,
                    Value::Integer(n) => n.to_string(),
                    Value::Float(n) => n.to_string(),
                    Value::Boolean(b) => b.to_string(),
                    _ => return Err(fail(format!("unsupported env.{key}"))),
                };
                script.push_str(&format!("export {key}={}\n", quote(&text)));
            }
        }
    }
    Ok(script)
}

pub(crate) fn fingerprint(root: &Path) -> Result<String, ProviderError> {
    let input = Input::load_inner(root, true, false, target())?;
    let mut parts = vec![
        read(&input.definition)?,
        capture::optional_file_part(&root.join("mise.lock")),
        ADAPTER.as_bytes().to_vec(),
        target().as_bytes().to_vec(),
    ];
    for path in input.files {
        parts.push(capture::optional_file_part(&path));
    }
    // Lock sidecars (`npm:`'s `aube`) live under `.mise/locks`, and change
    // what is installed as much as the lock does.
    let locks = root.join(".mise/locks");
    let mut stack = vec![locks.clone()];
    let mut sidecars = Vec::new();
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                stack.push(path);
            } else {
                sidecars.push(path);
            }
        }
    }
    sidecars.sort();
    for path in sidecars {
        parts.push(
            path.strip_prefix(&locks)
                .unwrap_or(&path)
                .as_os_str()
                .as_encoded_bytes()
                .to_vec(),
        );
        parts.push(capture::optional_file_part(&path));
    }
    let parts: Vec<_> = parts.iter().map(Vec::as_slice).collect();
    Ok(capture::fingerprint(&parts))
}

pub(crate) const PROVIDER: &str = "mise";

pub(crate) fn store_root() -> Result<PathBuf, ProviderError> {
    artifacts::root(PROVIDER)
}

pub(crate) fn lease() -> Result<artifacts::StoreLock, ProviderError> {
    artifacts::lease(PROVIDER)
}

fn isolated_env(object: &Path) -> Result<BTreeMap<String, String>, ProviderError> {
    let mut env = BTreeMap::from([("PATH".into(), capture::CANONICAL_PATH.into())]);
    for (key, path) in [
        ("HOME", "home"),
        ("MISE_DATA_DIR", "data"),
        // Both default from other roots: installs from the data directory,
        // system installs from a host path mise would otherwise treat as
        // already-installed tools living outside the object.
        ("MISE_INSTALLS_DIR", "data/installs"),
        ("MISE_SYSTEM_INSTALLS_DIR", "system-installs"),
        ("MISE_CONFIG_DIR", "config"),
        ("MISE_STATE_DIR", "state"),
        ("MISE_CACHE_DIR", "cache"),
        ("MISE_SYSTEM_CONFIG_DIR", "system-config"),
        ("MISE_SYSTEM_DATA_DIR", "system-data"),
        ("MISE_TMP_DIR", "tmp"),
    ] {
        let path = object.join(path);
        std::fs::create_dir_all(&path).map_err(|e| fail(e.to_string()))?;
        env.insert(key.into(), path.to_string_lossy().into_owned());
    }
    let empty = object.join("empty.toml");
    std::fs::write(&empty, b"").map_err(|e| fail(e.to_string()))?;
    for key in ["MISE_GLOBAL_CONFIG_FILE", "MISE_SYSTEM_CONFIG_FILE"] {
        env.insert(key.into(), empty.to_string_lossy().into_owned());
    }
    for (key, value) in [
        (
            "MISE_CEILING_PATHS",
            object.parent().unwrap().to_string_lossy().into_owned(),
        ),
        (
            "MISE_TRUSTED_CONFIG_PATHS",
            object.to_string_lossy().into_owned(),
        ),
        ("MISE_LOCKED", "1".into()),
        ("MISE_LOCKED_REQUIRE_CHECKSUM", "1".into()),
        ("MISE_USE_VERSIONS_HOST", "0".into()),
        ("MISE_COLOR", "0".into()),
    ] {
        env.insert(key.into(), value);
    }
    for key in ["HTTPS_PROXY", "HTTP_PROXY", "NO_PROXY", "SSL_CERT_FILE"] {
        if let Ok(value) = std::env::var(key) {
            env.insert(key.into(), value);
        }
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
        .map_err(|e| fail(format!("starting mise: {e}")))?;
    if !output.status.success() {
        // Do not forward arbitrary installer output: it can contain proxy URLs
        // and credentials. The user can diagnose the command with doctor.
        return Err(fail(format!(
            "mise {} failed ({}); check locked URLs/checksums, network access and `devcroft doctor`",
            args.join(" "),
            output.status
        )));
    }
    Ok(output.stdout)
}

fn version(text: &str) -> Result<(u32, u32, u32), ProviderError> {
    artifacts::release(PROVIDER, text)
}

fn installed_digest(root: &Path) -> Result<String, ProviderError> {
    artifacts::installed_digest(PROVIDER, root)
}

pub(crate) fn resolve(
    root: &Path,
    skip_hooks: bool,
    materialization: Option<&super::Materialization<'_>>,
) -> Result<Resolution, ProviderError> {
    let input = Input::load(root, skip_hooks)?;
    if target() == "unqualified" {
        return Err(fail(
            "runtime is qualified only on native Linux/macOS ARM64 (glibc on Linux)",
        ));
    }
    #[cfg(all(target_os = "linux", target_env = "musl"))]
    return Err(fail("musl runtime has not been qualified"));
    let binary = crate::paths::resolve_on_path("mise").ok_or(ProviderError::MissingBinary {
        provider: "mise",
        hint: "devcroft doctor",
    })?;
    // The file the policy grants: never the directory a `PATH` entry
    // links from.
    let binary = binary.canonicalize().map_err(|e| fail(e.to_string()))?;
    for path in &input.files {
        if !path.is_file() {
            return Err(fail(format!(
                "activation input {} is missing",
                path.display()
            )));
        }
    }
    let _lease = lease()?;
    // The version invocation also gets an empty HOME and directory overrides.
    // It sees no project definition. Its directory is never a runtime grant.
    let version_dir = store_root()?.join(".version");
    let bootstrap_env = isolated_env(&version_dir)?;
    let version_output =
        String::from_utf8(run(&binary, &["--version"], &version_dir, &bootstrap_env)?)
            .map_err(|e| fail(e.to_string()))?;
    let installed_version = version(&version_output)?;
    if installed_version < version(QUALIFIED_VERSION)? {
        return Err(fail(format!(
            "requires mise >= {QUALIFIED_VERSION}; found {}",
            version_output.trim()
        )));
    }
    if let Some(min) = &input.min_version
        && installed_version < version(min)?
    {
        return Err(fail(format!("project requires mise {min}")));
    }
    if installed_version > version(QUALIFIED_VERSION)? {
        eprintln!(
            "devcroft: warning: mise {} is newer than qualified {QUALIFIED_VERSION}",
            version_output.split_whitespace().next().unwrap()
        );
    }
    let derived = toml::to_string(&BTreeMap::from([("tools", &input.tools)]))
        .map_err(|e| fail(e.to_string()))?;
    let locked = input.locked()?;
    // Degraded, so said once, with the reason and the fallback (C7).
    let version_only: Vec<&str> = locked
        .iter()
        .filter(|l| l.pin == Pin::Version)
        .map(|l| l.tool.as_str())
        .collect();
    if !version_only.is_empty() {
        eprintln!(
            "devcroft: warning: mise tools pinned by version only: {} (their dependencies are \
             not pinned by mise.lock, so the installer resolves them; fallback: the installed \
             object is reused until the lock changes or `devcroft up --recreate`)",
            version_only.join(", ")
        );
    }
    let mut hash = Sha256::new();
    let mut parts: Vec<&[u8]> = vec![
        ADAPTER.as_bytes(),
        derived.as_bytes(),
        &input.lock,
        target().as_bytes(),
        version_output.as_bytes(),
    ];
    let sidecar_parts: Vec<(String, &[u8])> = locked
        .iter()
        .flat_map(|l| &l.sidecars)
        .flat_map(|c| {
            c.files
                .iter()
                .map(|(f, b)| (c.path.join(f).to_string_lossy().into_owned(), b.as_slice()))
        })
        .collect();
    for (name, bytes) in &sidecar_parts {
        parts.push(name.as_bytes());
        parts.push(bytes);
    }
    for part in parts {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part);
    }
    let id: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    let store = store_root()?;
    let object = store.join(&id);
    let lock = artifacts::lock(&store.join(format!(".{id}.lock")), true)?;
    let receipt = object.join(artifacts::RECEIPT);
    if !receipt.exists() {
        let Some(ctx) = materialization else {
            return Err(fail(format!(
                "object {id} is not installed; `devcroft up` installs it"
            )));
        };
        if object.exists() {
            artifacts::remove_object(&object).map_err(|e| fail(e.to_string()))?;
        }
        std::fs::create_dir_all(&object).map_err(|e| fail(e.to_string()))?;
        let installed = materialize(
            ctx, &binary, &input, &locked, &derived, &object, &store, &id, &lock,
        );
        if installed.is_err() {
            let _ = artifacts::remove_object(&object);
        }
        installed?;
    } else if read(&receipt)? != installed_digest(&object.join("data/installs"))?.as_bytes() {
        return Err(fail(format!(
            "object {id} failed its content digest; remove its consumers and recreate it"
        )));
    }
    let sidecars_intact = locked.iter().flat_map(|l| &l.sidecars).all(|c| {
        c.files
            .iter()
            .all(|(f, b)| std::fs::read(object.join(&c.path).join(f)).ok().as_deref() == Some(b))
    });
    if read(&object.join("mise.toml"))? != derived.as_bytes()
        || read(&object.join("mise.lock"))? != input.lock
        || !sidecars_intact
    {
        return Err(fail(
            "stored configuration differs from its recipe; refusing activation",
        ));
    }
    // Captured confined, with the install, and kept with the object: it
    // depends only on the object.
    let activated: BTreeMap<String, String> =
        serde_json::from_slice(&read(&object.join(ENV_CAPTURE))?)
            .map_err(|e| fail(format!("mise env JSON: {e}")))?;
    let installs = object.join("data/installs");
    let mut resolved = BTreeMap::new();
    let paths: Vec<_> = activated
        .get("PATH")
        .into_iter()
        .flat_map(|v| v.split(':'))
        .filter(|p| {
            Path::new(p)
                .canonicalize()
                .is_ok_and(|p| p.starts_with(&installs))
        })
        .map(str::to_owned)
        .collect();
    if paths.is_empty() {
        return Err(fail("mise produced no installed tool PATH"));
    }
    // Nothing else from the installer process (HOME, proxy credentials, mise
    // directories, env snapshots) enters a runtime environment.
    resolved.insert("PATH".into(), paths.join(":"));
    let mut grants = vec![installs.to_string_lossy().into_owned()];
    // No shell of mise's own: a tool that installs `sh` is found on the
    // `PATH` above, and an environment without one gets the host's from the
    // common runtime layer (`crate::runtime::layer`, `add-own-userland`
    // 3.3), which used to be a private copy here.
    #[cfg(target_os = "linux")]
    if Path::new("/etc/ssl/openssl.cnf").is_file() {
        grants.push("/etc/ssl/openssl.cnf".into());
    }
    // Go's default caches are below the sandbox HOME; its toolchain chooser
    // must never fetch a different compiler during a supposedly locked session.
    resolved.insert("GOTOOLCHAIN".into(), "local".into());
    grants.extend(runtime_grants(&installs)?);
    grants.sort();
    grants.dedup();
    Ok(Resolution {
        env: resolved,
        unset: vec![],
        read_only_grants: grants,
        activation_script: (!input.activation.is_empty()).then_some(input.activation),
        services: ServiceSupport::Unsupported,
        ran_activation_hook: false,
    })
}

/// What a VM-mode preparation VM installs for its Linux guest: the same
/// tools-only configuration, lock and hosts as a native install.
pub(crate) struct GuestInstall {
    /// The derived `mise.toml`.
    pub config: String,
    /// The project's `[env]` as shell exports, without its `_.source` scripts.
    pub activation: String,
    /// Whether `_.source` lines were left out.
    pub sources_scripts: bool,
    pub hosts: Vec<String>,
    /// Lock sidecar directories, relative to the project.
    pub sidecars: Vec<PathBuf>,
}

pub(crate) fn guest_install(
    root: &Path,
    target: &'static str,
) -> Result<GuestInstall, ProviderError> {
    let input = Input::load_inner(root, false, true, target)?;
    if let Some(min) = &input.min_version
        && version(QUALIFIED_VERSION)? < version(min)?
    {
        return Err(fail(format!(
            "project requires mise {min}; VM mode installs with {QUALIFIED_VERSION}"
        )));
    }
    for path in &input.files {
        if !path.is_file() {
            return Err(fail(format!(
                "activation input {} is missing",
                path.display()
            )));
        }
    }
    // A tool locked by URL for other platforms only has nothing for this one;
    // one that records no platform is pinned by version on every platform.
    let lock: toml::Table = toml::from_str(&String::from_utf8_lossy(&input.lock))
        .map_err(|e| fail(format!("mise.lock: {e}")))?;
    let locked = input.locked()?;
    for tool in locked.iter().filter(|l| l.pin == Pin::Version) {
        let elsewhere = lock["tools"][&tool.tool]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_table)
            .flat_map(toml::Table::keys)
            .any(|k| k.starts_with("platforms."));
        if elsewhere {
            return Err(fail(format!(
                "mise.lock: {} has no {target} artifact; run `mise lock --platform {target}`",
                tool.tool
            )));
        }
    }
    let (mut hosts, extra) = hosts(&locked);
    hosts.extend(extra.into_iter().map(|(_, h)| h));
    let mut activation = input.activation.clone();
    for line in &input.sourced {
        activation = activation.replacen(line, "", 1);
    }
    Ok(GuestInstall {
        config: toml::to_string(&BTreeMap::from([("tools", &input.tools)]))
            .map_err(|e| fail(e.to_string()))?,
        activation,
        sources_scripts: !input.sourced.is_empty(),
        hosts,
        sidecars: locked
            .into_iter()
            .flat_map(|l| l.sidecars)
            .map(|c| c.path)
            .collect(),
    })
}

/// Where the confined `mise env --json` writes, in the object's root.
const ENV_CAPTURE: &str = "env.json";

/// GitHub serves a release download by redirecting to this host
/// (`evidence/confined-install-macos-arm64.json`).
const GITHUB_RELEASE_ASSETS: &str = "release-assets.githubusercontent.com";

fn url_host(url: &str) -> Option<String> {
    let rest = url.strip_prefix("https://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit_once(':').map_or(authority, |(h, _)| h);
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}

/// The hosts the materialization proxy allows (C3): every host in the
/// selected lock entries' URLs, and each backend's hosts beyond the lock, as
/// measured in Group 0 (`evidence/confined-install-macos-arm64.json`). A
/// backend not listed reaches only the lock's hosts, and a host it needs
/// beyond them fails with that host named.
fn hosts(locked: &[Locked]) -> (Vec<String>, Vec<(&'static str, String)>) {
    let mut lock_hosts: Vec<String> = Vec::new();
    let mut backend_hosts: Vec<(&'static str, String)> = Vec::new();
    let mut add = |backend: &'static str, host: &str| {
        if !backend_hosts.iter().any(|(_, h)| h == host) {
            backend_hosts.push((backend, host.to_owned()));
        }
    };
    for l in locked {
        let backend: &'static str = match l.backend.split(':').next().unwrap_or_default() {
            "core" => "core",
            "http" => "http",
            "aqua" => "aqua",
            "github" => "github",
            "ubi" => "ubi",
            "spm" => "spm",
            "npm" => "npm",
            "go" => "go",
            "conda" => "conda",
            "cargo" => "cargo",
            "pipx" => "pipx",
            "gem" => "gem",
            "asdf" => "asdf",
            "vfox" => "vfox",
            _ => "other",
        };
        let mut github = false;
        for host in l.urls.iter().filter_map(|u| url_host(u)) {
            github |= host == "github.com";
            if !lock_hosts.contains(&host) {
                lock_hosts.push(host);
            }
        }
        if github {
            add(backend, GITHUB_RELEASE_ASSETS);
        }
        match backend {
            "ubi" => {
                add(backend, "api.github.com");
                add(backend, GITHUB_RELEASE_ASSETS);
            }
            "spm" => add(backend, "api.github.com"),
            "npm" => add(backend, "registry.npmjs.org"),
            "go" => {
                add(backend, "proxy.golang.org");
                add(backend, "sum.golang.org");
            }
            _ => {}
        }
    }
    backend_hosts.retain(|(_, h)| !lock_hosts.contains(h));
    (lock_hosts, backend_hosts)
}

/// Installs and captures the object confined, then seals it.
#[allow(clippy::too_many_arguments)]
fn materialize(
    ctx: &super::Materialization<'_>,
    binary: &Path,
    input: &Input,
    locked: &[Locked],
    derived: &str,
    object: &Path,
    store: &Path,
    id: &str,
    lock: &artifacts::StoreLock,
) -> Result<(), ProviderError> {
    std::fs::write(object.join("mise.toml"), derived).map_err(|e| fail(e.to_string()))?;
    std::fs::write(object.join("mise.lock"), &input.lock).map_err(|e| fail(e.to_string()))?;
    let mut inputs: Vec<(PathBuf, &[u8])> = vec![
        (object.join("mise.toml"), derived.as_bytes()),
        (object.join("mise.lock"), &input.lock),
    ];
    for sidecar in locked.iter().flat_map(|l| &l.sidecars) {
        for (file, bytes) in &sidecar.files {
            let at = object.join(&sidecar.path).join(file);
            if let Some(parent) = at.parent() {
                std::fs::create_dir_all(parent).map_err(|e| fail(e.to_string()))?;
            }
            std::fs::write(&at, bytes).map_err(|e| fail(e.to_string()))?;
            inputs.push((at, bytes));
        }
    }
    let mut env = isolated_env(object)?;
    // The caller's proxy and CA file are not the installer's: it reaches the
    // network through the materialization proxy, and the CA file may be a
    // path the policy does not grant.
    for key in ["HTTPS_PROXY", "HTTP_PROXY", "NO_PROXY", "SSL_CERT_FILE"] {
        env.remove(key);
    }
    env.insert("MISE_YES".into(), "1".into());
    // mise wraps core node's `npm` in a `#!/usr/bin/env bash` script of its
    // own, for reshimming, which a session can't run: sessions have no
    // `bash` (measured, task 2.2). Without it `npm` is node's own.
    env.insert("MISE_NODE_NPM_SHIM".into(), "false".into());
    // Verifiers that fetch from hosts beyond the lock's (attestations,
    // SLSA provenance) are off, as in the Group 0 measurement; the lock's
    // checksums are still verified (`MISE_LOCKED_REQUIRE_CHECKSUM`).
    for key in [
        "MISE_PYTHON_GITHUB_ATTESTATIONS",
        "MISE_GITHUB_GITHUB_ATTESTATIONS",
        "MISE_GITHUB_SLSA",
        "MISE_AQUA_GITHUB_ATTESTATIONS",
        "MISE_AQUA_SLSA",
        "MISE_AQUA_COSIGN",
        "MISE_AQUA_MINISIGN",
    ] {
        env.insert(key.into(), "false".into());
    }
    let (lock_hosts, backend_hosts) = hosts(locked);
    // C6, measured (task 2.6): `url_replacements` does send a brokered
    // host's requests to the broker's endpoint, but the route admits only a
    // request carrying the session token in the broker's header, and mise
    // sends none on a download (401). A CONNECT tunnel would carry no
    // credential either. So a brokered host can't be served for mise, and is
    // refused by name rather than fetched without its credential.
    let reached: Vec<String> = lock_hosts
        .iter()
        .cloned()
        .chain(backend_hosts.iter().map(|(_, h)| h.clone()))
        .collect();
    let brokers = crate::lifecycle::materialize::needed_brokers(ctx.brokers, &reached);
    if let Some(b) = brokers.first() {
        return Err(fail(format!(
            "credentials.broker (`{}`): this lock reaches `{}`, and mise sends no credential \
             header on a download, so a broker's endpoint refuses it; mise can't install from \
             a brokered host (add-confined-materialization 2.6)",
            b.env, b.host
        )));
    }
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
        host_libraries: artifacts::installer_libraries(PROVIDER, binary)?,
        host_files: Vec::new(),
        trust_store: Vec::new(),
        project_read: None,
        lock_hosts,
        backend_hosts,
        broker_hosts: Vec::new(),
        keychain: crate::policy::KeychainDenial::DataProtectionOnly,
    };
    let project = input
        .definition
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    let installer = |args: &[&str], stdout: Option<PathBuf>| crate::lifecycle::Installer {
        program: binary.to_path_buf(),
        args: args.iter().map(|a| (*a).to_owned()).collect(),
        env: env.clone(),
        stdout,
    };
    let policy = crate::lifecycle::materialize::install(
        ctx,
        grants.clone(),
        installer(&["install", "--locked"], None),
        &project,
        &[],
        &[],
    )?;
    crate::lifecycle::materialize::install(
        ctx,
        grants,
        installer(&["env", "--json"], Some(object.join(ENV_CAPTURE))),
        &project,
        &[],
        &[],
    )?;
    if read(&object.join("mise.lock"))? != input.lock {
        return Err(fail(
            "locked installation rewrote mise.lock; no object was published",
        ));
    }
    artifacts::seal(
        &artifacts::Seal {
            provider: PROVIDER,
            object,
            content: &object.join("data/installs"),
            inputs: &inputs,
            policy: &policy,
        },
        lock,
    )?;
    Ok(())
}

fn runtime_grants(installs: &Path) -> Result<Vec<String>, ProviderError> {
    let installed = installed_files(installs)?;
    let queue: Vec<_> = installed
        .iter()
        .filter(|p| std::fs::metadata(p).is_ok_and(|m| m.permissions().mode() & 0o111 != 0))
        .cloned()
        .collect();
    artifacts::library_grants(PROVIDER, &installed, queue)
}

fn installed_files(installs: &Path) -> Result<Vec<PathBuf>, ProviderError> {
    fn collect(root: &Path, out: &mut Vec<PathBuf>) -> Result<(), ProviderError> {
        for entry in std::fs::read_dir(root).map_err(|e| fail(e.to_string()))? {
            let entry = entry.map_err(|e| fail(e.to_string()))?;
            let kind = entry.file_type().map_err(|e| fail(e.to_string()))?;
            if kind.is_dir() {
                collect(&entry.path(), out)?;
            } else if kind.is_file() {
                out.push(entry.path());
            }
        }
        Ok(())
    }
    let mut installed = vec![];
    collect(installs, &mut installed)?;
    Ok(installed)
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
    fn fixture(env: &str) -> Fixture {
        let path = std::env::temp_dir().join(format!(
            "devcroft-mise-input-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("mise.toml"),format!("[tools]\n'http:probe'={{version='1.0.0',url='https://example.com/probe.tar.gz'}}\n{env}")).unwrap();
        std::fs::write(path.join("mise.lock"),format!("lockfile_version=4\n[[tools.'http:probe']]\nversion='1.0.0'\nbackend='http:probe'\nspecifiers=['1.0.0']\n[tools.'http:probe'.'platforms.{}']\nurl='https://example.com/probe.tar.gz'\nchecksum='sha256:{}'\n",target(),"0".repeat(64))).unwrap();
        Fixture(path.canonicalize().unwrap())
    }
    #[test]
    fn directives_keep_source_order_and_never_run_while_parsing() {
        let f = fixture(
            "[env]\n_.path='bin'\nBEFORE='one'\n_.source='activation.sh'\nAFTER='two'\nREMOVED=false\n",
        );
        std::fs::write(
            f.0.join("activation.sh"),
            "echo forbidden > marker\nexport AFTER=source\n",
        )
        .unwrap();
        let input = Input::load(&f.0, false).unwrap();
        let script = &input.activation;
        assert!(script.find("export BEFORE").unwrap() < script.find(". '").unwrap());
        assert!(script.find(". '").unwrap() < script.find("export AFTER").unwrap());
        assert!(script.contains("unset REMOVED"));
        assert!(!f.0.join("marker").exists());
        assert!(script.contains(&format!("{}/bin", f.0.display())));
    }
    #[test]
    fn settings_false_and_hooks_are_not_silently_ignored() {
        for (text, key) in [
            ("[settings]\nnode.compile=false", "settings.node"),
            ("[hooks]\nenter='touch host'", "[hooks]"),
            ("[env]\nBAD='{{ exec(command=\"touch host\") }}'", "env.BAD"),
        ] {
            let f = fixture(text);
            let error = Input::load(&f.0, false)
                .err()
                .expect("declaration must be refused")
                .to_string();
            assert!(error.contains(key), "{error}");
        }
    }
    #[test]
    fn missing_scripts_and_locks_change_fingerprints() {
        let f = fixture("[env]\n_.source='activation.sh'\n_.file='.env'\n");
        std::fs::write(f.0.join("activation.sh"), "export X=one").unwrap();
        std::fs::write(f.0.join(".env"), "X=two\n").unwrap();
        let before = fingerprint(&f.0).unwrap();
        std::fs::remove_file(f.0.join("activation.sh")).unwrap();
        let after = fingerprint(&f.0).unwrap();
        assert_ne!(before, after);
        std::fs::remove_file(f.0.join("mise.lock")).unwrap();
        assert_ne!(after, fingerprint(&f.0).unwrap());
    }
    #[test]
    fn daemons_require_the_explicit_skip_context() {
        let f = fixture("[daemons]\npostgres='18'\n");
        assert!(
            Input::load(&f.0, false)
                .err()
                .unwrap()
                .to_string()
                .contains("[daemons]")
        );
        assert!(Input::load(&f.0, true).is_ok());
    }
    #[test]
    fn ambiguous_and_alternate_configuration_is_refused() {
        for extra in [
            ".mise.toml",
            "mise.local.toml",
            ".miserc.toml",
            ".config/mise/conf.d/extra.toml",
            ".config/mise/conf.d/extra/mise.toml",
            ".config/mise/config.toml",
            ".config/mise/mise.toml",
            ".config/mise.toml",
            ".mise/conf.d/extra.toml",
            ".mise/conf.d/extra/mise.toml",
            ".mise/config.toml",
            "mise/conf.d/extra.toml",
            "mise/conf.d/extra/mise.toml",
            "mise/config.toml",
            ".config/mise/config.local.toml",
            ".config/mise/mise.local.toml",
            ".config/mise.local.toml",
            ".config/miserc.toml",
            ".miserc.local.toml",
            ".tool-versions",
            ".mise/locks/dependency.toml",
            ".mise/config.production.local.toml",
            "mise.production.local.toml",
        ] {
            let f = fixture("");
            let path = f.0.join(extra);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "").unwrap();
            assert!(
                Input::load(&f.0, false)
                    .err()
                    .unwrap()
                    .to_string()
                    .contains(extra)
            );
        }
    }
    #[test]
    fn unsupported_declarations_fail_by_name() {
        for table in [
            "hooks",
            "watch_files",
            "plugins",
            "alias",
            "tool_alias",
            "future",
        ] {
            let f = fixture(&format!("[{table}]\nx=false\n"));
            assert!(
                Input::load(&f.0, false)
                    .err()
                    .unwrap()
                    .to_string()
                    .contains(table)
            );
        }
        for tool in [
            "node",
            "core:go",
            "aqua:junegunn/fzf",
            "github:a/b",
            "conda:python",
            "asdf:x",
        ] {
            let f = fixture("");
            let file = f.0.join("mise.toml");
            std::fs::write(&file, format!("[tools]\n'{tool}'='1'\n")).unwrap();
            assert!(
                Input::load(&f.0, false)
                    .err()
                    .unwrap()
                    .to_string()
                    .contains(tool)
            );
        }
    }
    /// Task 2.2: the subprocess environment is an allowlist. Nothing ambient
    /// crosses except the four proxy/CA names, so a caller's `MISE_ENV`,
    /// `MISE_LOCKED_REQUIRE_CHECKSUM=0`, a token, or the real `HOME` (and the
    /// default-package files under it) cannot reach mise.
    #[test]
    fn the_installer_environment_is_built_not_inherited() {
        let f = fixture("");
        let object = f.0.join("object");
        let env = isolated_env(&object).unwrap();
        let forwarded = ["HTTPS_PROXY", "HTTP_PROXY", "NO_PROXY", "SSL_CERT_FILE"];
        for key in env.keys() {
            assert!(
                key == "HOME"
                    || key == "PATH"
                    || key.starts_with("MISE_")
                    || forwarded.contains(&key.as_str()),
                "unexpected variable {key}"
            );
        }
        assert!(!env.contains_key("MISE_ENV"));
        assert_eq!(env["MISE_LOCKED"], "1");
        assert_eq!(env["MISE_LOCKED_REQUIRE_CHECKSUM"], "1");
        assert_eq!(env["PATH"], capture::CANONICAL_PATH);
        let real_home = std::env::var("HOME").unwrap_or_default();
        assert_ne!(env["HOME"], real_home);
        for key in [
            "HOME",
            "MISE_DATA_DIR",
            "MISE_INSTALLS_DIR",
            "MISE_SYSTEM_INSTALLS_DIR",
            "MISE_CONFIG_DIR",
            "MISE_STATE_DIR",
            "MISE_CACHE_DIR",
            "MISE_SYSTEM_CONFIG_DIR",
            "MISE_SYSTEM_DATA_DIR",
            "MISE_TMP_DIR",
            "MISE_GLOBAL_CONFIG_FILE",
            "MISE_SYSTEM_CONFIG_FILE",
            "MISE_TRUSTED_CONFIG_PATHS",
        ] {
            assert!(
                Path::new(&env[key]).starts_with(&object),
                "{key} = {}",
                env[key]
            );
        }
        assert_eq!(
            env["MISE_INSTALLS_DIR"],
            object.join("data/installs").to_string_lossy()
        );
        assert!(std::fs::read_dir(&env["HOME"]).unwrap().next().is_none());
    }
    /// Task 6.4: `{{config_root}}` and relative paths name the project, never
    /// the derived directory; an edited source file is a different input.
    #[test]
    fn config_root_is_the_project_and_an_edited_source_is_stale() {
        let f = fixture(
            "[env]\nCACHE='{{config_root}}/.cache'\nSPACED='{{ config_root }}/x'\n_.source='a.sh'\n",
        );
        std::fs::write(f.0.join("a.sh"), "export A=1\n").unwrap();
        let input = Input::load(&f.0, false).unwrap();
        let root = f.0.display().to_string();
        assert!(
            input
                .activation
                .contains(&format!("export CACHE='{root}/.cache'"))
        );
        assert!(
            input
                .activation
                .contains(&format!("export SPACED='{root}/x'"))
        );
        assert!(input.activation.contains(&format!(". '{root}/a.sh'")));
        let before = fingerprint(&f.0).unwrap();
        std::fs::write(f.0.join("a.sh"), "export A=2\n").unwrap();
        assert_ne!(before, fingerprint(&f.0).unwrap());
    }
    #[test]
    fn env_inputs_are_refused_when_they_leave_the_project_or_are_not_dotenv() {
        for (text, needle) in [
            ("[env]\n_.source='../outside.sh'\n", "escapes the project"),
            ("[env]\n_.path='/usr/bin'\n", "escapes the project"),
            ("[env]\n_.file='vars.json'\n", "only dotenv"),
            ("[env]\n_.file='vars.yaml'\n", "only dotenv"),
            ("[env]\n_.python.venv='.venv'\n", "env._.python"),
            ("[env]\nX={value='a',redact=true}\n", "env.X.redact"),
        ] {
            let f = fixture(text);
            let error = Input::load(&f.0, false).err().expect(text).to_string();
            assert!(error.contains(needle), "{text}: {error}");
        }
    }
    #[test]
    fn competing_manifests_are_named_together() {
        let f = fixture("");
        std::fs::copy(f.0.join("mise.toml"), f.0.join(".mise.toml")).unwrap();
        let error = Input::load(&f.0, false).err().unwrap().to_string();
        assert!(
            error.contains("mise.toml") && error.contains(".mise.toml"),
            "{error}"
        );
    }
    #[test]
    fn a_lock_without_this_platform_or_checksum_is_refused_before_mise_runs() {
        let f = fixture("");
        let p = f.0.join("mise.lock");
        let raw = std::fs::read_to_string(&p).unwrap();
        std::fs::write(
            &p,
            raw.replace(&format!("platforms.{}", target()), "platforms.other"),
        )
        .unwrap();
        let error = Input::load(&f.0, false).err().unwrap().to_string();
        assert!(error.contains("missing platform"), "{error}");
        let no_checksum: String = raw
            .lines()
            .filter(|l| !l.starts_with("checksum"))
            .map(|l| format!("{l}\n"))
            .collect();
        std::fs::write(&p, no_checksum).unwrap();
        let error = Input::load(&f.0, false).err().unwrap().to_string();
        assert!(error.contains("needs a checksum"), "{error}");
        // No lock at all: refused with the corrective hint, never relocked.
        std::fs::remove_file(&p).unwrap();
        let error = Input::load(&f.0, false).err().unwrap().to_string();
        assert!(error.contains("has no mise.lock"), "{error}");
        assert!(error.contains("run `mise lock`"), "{error}");
        assert!(!p.exists(), "the refusal created a lock");
    }
    #[test]
    fn lock_checks_happen_without_a_mise_process() {
        let f = fixture("");
        let p = f.0.join("mise.lock");
        let raw = std::fs::read_to_string(&p).unwrap();
        for (from, to) in [
            ("sha256:", "sha512:"),
            ("backend='http:probe'", "backend='core:node'"),
            ("probe.tar.gz'", "different.tar.gz'"),
        ] {
            std::fs::write(&p, raw.replace(from, to)).unwrap();
            assert!(Input::load(&f.0, false).is_err());
        }
    }

    /// 2.2: a core tool and a bare registry name, resolved by the lock to
    /// their backends, are admitted; the lock's hosts are what the proxy
    /// allows, with GitHub's release redirect for a GitHub download.
    #[test]
    fn core_and_bare_registry_tools_are_admitted_through_the_lock() {
        let f = fixture("");
        std::fs::write(
            f.0.join("mise.toml"),
            "[tools]\nnode = '24'\nripgrep = '14.1.1'\n",
        )
        .unwrap();
        std::fs::write(
            f.0.join("mise.lock"),
            format!(
                "lockfile_version=4\n\
                 [[tools.node]]\nversion='24.23.0'\nbackend='core:node'\nspecifiers=['24']\n\
                 [tools.node.'platforms.{t}']\nurl='https://nodejs.org/dist/node.tar.gz'\nchecksum='sha256:{z}'\n\
                 [[tools.ripgrep]]\nversion='14.1.1'\nbackend='aqua:BurntSushi/ripgrep'\nspecifiers=['14.1.1']\n\
                 [tools.ripgrep.'platforms.{t}']\nurl='https://github.com/BurntSushi/ripgrep/rg.tar.gz'\n\
                 url_api='https://api.github.com/repos/BurntSushi/ripgrep/releases/assets/1'\nchecksum='sha256:{z}'\n",
                t = target(),
                z = "0".repeat(64)
            ),
        )
        .unwrap();
        let input = Input::load(&f.0, false).unwrap();
        let locked = input.locked().unwrap();
        let (lock_hosts, backend_hosts) = hosts(&locked);
        assert_eq!(lock_hosts, ["nodejs.org", "github.com", "api.github.com"]);
        assert_eq!(
            backend_hosts,
            [("aqua", "release-assets.githubusercontent.com".to_owned())]
        );
    }

    /// A lock URL with credentials or a fragment, a checksum-less download,
    /// and a tool option neither 2.2 nor 2.3 admits are each refused by name.
    #[test]
    fn credentials_fragments_and_unadmitted_options_are_refused() {
        let f = fixture("");
        let p = f.0.join("mise.lock");
        let raw = std::fs::read_to_string(&p).unwrap();
        for (from, to, needle) in [
            (
                "https://example.com/probe",
                "https://u:p@example.com/probe",
                "without credentials",
            ),
            ("probe.tar.gz'", "probe.tar.gz#frag'", "or fragments"),
        ] {
            std::fs::write(&p, raw.replacen(from, to, 2)).unwrap();
            let error = Input::load(&f.0, false).err().unwrap().to_string();
            assert!(error.contains(needle), "{error}");
        }
        std::fs::write(&p, &raw).unwrap();
        std::fs::write(
            f.0.join("mise.toml"),
            "[tools]\nnode = { version = '24', exe = 'x' }\n",
        )
        .unwrap();
        let error = Input::load(&f.0, false).err().unwrap().to_string();
        assert!(error.contains("unsupported tools.node.exe"), "{error}");
    }

    /// `npm:`'s `aube` sidecar: admitted only when one of its files has the
    /// digest the lock records, and it must lie inside the project.
    #[test]
    fn a_lock_sidecar_must_match_its_recorded_digest() {
        let f = fixture("");
        std::fs::write(f.0.join("mise.toml"), "[tools]\n'npm:prettier' = '3.3.3'\n").unwrap();
        let dir = f.0.join(".mise/locks/npm-prettier/3.3.3");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("aube-lock.yaml"), "lockfileVersion: '9.0'\n").unwrap();
        std::fs::write(dir.join("package.json"), "{}\n").unwrap();
        let digest: String = Sha256::digest(b"lockfileVersion: '9.0'\n")
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let lock = |digest: &str, path: &str| {
            format!(
                "lockfile_version=4\n[[tools.'npm:prettier']]\nversion='3.3.3'\n\
                 aube = {{ path = '{path}', digest = 'sha256:{digest}' }}\n\
                 backend='npm:prettier'\nspecifiers=['3.3.3']\n"
            )
        };
        std::fs::write(
            f.0.join("mise.lock"),
            lock(&digest, ".mise/locks/npm-prettier/3.3.3"),
        )
        .unwrap();
        let locked = Input::load(&f.0, false).unwrap().locked().unwrap();
        assert_eq!(locked[0].sidecars[0].files.len(), 2);
        std::fs::write(
            f.0.join("mise.lock"),
            lock(&"1".repeat(64), ".mise/locks/npm-prettier/3.3.3"),
        )
        .unwrap();
        let error = Input::load(&f.0, false).err().unwrap().to_string();
        assert!(error.contains("recorded digest"), "{error}");
        std::fs::write(f.0.join("mise.lock"), lock(&digest, "../outside")).unwrap();
        assert!(Input::load(&f.0, false).is_err());
    }

    /// 2.3: `postinstall` and `install_env` are admitted; an `install_env`
    /// that names a credential, turns off TLS verification or points
    /// outside the project is refused by name.
    #[test]
    fn postinstall_and_install_env_are_admitted_within_limits() {
        let f = fixture("");
        let toml = |options: &str| {
            format!(
                "[tools]\n'http:probe' = {{ version = '1.0.0', url = \
                 'https://example.com/probe.tar.gz', {options} }}\n"
            )
        };
        std::fs::write(
            f.0.join("mise.toml"),
            toml("postinstall = 'echo ok > done', install_env = { CGO_ENABLED = '0' }"),
        )
        .unwrap();
        Input::load(&f.0, false).unwrap();
        for (options, needle) in [
            ("install_env = { GITHUB_TOKEN = 'x' }", "names a credential"),
            (
                "install_env = { NODE_TLS_REJECT_UNAUTHORIZED = '0' }",
                "TLS verification",
            ),
            (
                "install_env = { CC = '/opt/elsewhere/cc' }",
                "outside the project",
            ),
            ("postinstall = '{{ exec(command=\"x\") }}'", "template"),
        ] {
            std::fs::write(f.0.join("mise.toml"), toml(options)).unwrap();
            let error = Input::load(&f.0, false).err().unwrap().to_string();
            assert!(error.contains(needle), "{options}: {error}");
        }
    }

    /// 2.4: a tool whose lock entry carries this target's URL and checksum
    /// is `bytes`; one with only a version is `version`.
    #[test]
    fn pin_levels_follow_what_the_lock_records() {
        let f = fixture("");
        std::fs::write(
            f.0.join("mise.toml"),
            "[tools]\n'http:probe' = { version = '1.0.0', url = 'https://example.com/probe.tar.gz' }\n\
             'cargo:hyperfine' = '1.19.0'\n",
        )
        .unwrap();
        let raw = std::fs::read_to_string(f.0.join("mise.lock")).unwrap();
        std::fs::write(
            f.0.join("mise.lock"),
            format!(
                "{raw}[[tools.'cargo:hyperfine']]\nversion='1.19.0'\nbackend='cargo:hyperfine'\n\
                 specifiers=['1.19.0']\n"
            ),
        )
        .unwrap();
        let mut pins = pins(&f.0).unwrap();
        pins.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            pins,
            [
                ("cargo:hyperfine".to_owned(), Pin::Version),
                ("http:probe".to_owned(), Pin::Bytes)
            ]
        );
    }
}
