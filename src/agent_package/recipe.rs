//! Agent recipe schema, validation, platform resolution, and canonical
//! `object_id` / `recipe_digest` computation.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::AgentPackageError;
use crate::config::is_env_var_name;
use crate::config::user::{RESERVED_VARS, is_bare_host, is_header_name_byte};

/// Supported recipe format version.
pub const RECIPE_SCHEMA_VERSION: u32 = 1;

/// Supported canonical serialization version for `object_id`.
pub const OBJECT_ID_SCHEMA_VERSION: u32 = 1;

/// Supported canonical serialization version for `recipe_digest`.
pub const RECIPE_DIGEST_SCHEMA_VERSION: u32 = 1;

/// Environment variables that search project toolchains/libraries; never
/// permitted in `requires.runtime_env`.
const PROJECT_SEARCH_PATH_VARS: &[&str] = &[
    "PATH",
    "PYTHONPATH",
    "GOPATH",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "NODE_PATH",
    "RUBYLIB",
    "PERL5LIB",
    "LD_LIBRARY_PATH",
    "DYLD_LIBRARY_PATH",
    "DYLD_FALLBACK_LIBRARY_PATH",
    "CLASSPATH",
    "PKG_CONFIG_PATH",
];

/// Environment variable names and prefixes forbidden in `[launch.env]`.
const LAUNCH_FORBIDDEN_EXACT: &[&str] = &["PATH", "HOME"];
const LAUNCH_FORBIDDEN_PREFIXES: &[&str] = &["XDG_", "LD_", "DYLD_"];
/// The sandbox's own temp variables, which devcroft sets: a recipe's
/// `temp_env` copies `TMPDIR` into other names, never into these.
const TEMP_VARS: &[&str] = &["TMPDIR", "TMP", "TEMP"];
/// Names a recipe's `shell_env` may not take, besides the ones above: the
/// session's shell, the startup files a shell reads, and devcroft's own.
const SHELL_VARS: &[&str] = &["SHELL", "ENV", "BASH_ENV"];
const DEVCROFT_PREFIX: &str = "DEVCROFT_";

/// Where a recipe originated.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum RecipeSource {
    /// Compiled into the devcroft binary from `agents/recipes/`.
    Embedded,
    /// Loaded from the user's `agents/` configuration directory.
    User(PathBuf),
}

impl RecipeSource {
    /// Human-readable label included in `agent list` and validation errors.
    pub fn display_label(&self) -> String {
        match self {
            Self::Embedded => "embedded".to_string(),
            Self::User(path) => format!("user ({})", path.display()),
        }
    }

    /// Short tag (`"embedded"` or `"user"`).
    pub fn kind_name(&self) -> &'static str {
        match self {
            Self::Embedded => "embedded",
            Self::User(_) => "user",
        }
    }
}

/// Supported CPU architecture for a recipe artifact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum CpuArch {
    Aarch64,
    X86_64,
}

impl CpuArch {
    /// Canonical string representation.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Aarch64 => "aarch64",
            Self::X86_64 => "x86_64",
        }
    }

    /// Parses `"aarch64"` or `"x86_64"`.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "aarch64" => Some(Self::Aarch64),
            "x86_64" => Some(Self::X86_64),
            _ => None,
        }
    }
}

impl fmt::Display for CpuArch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Linux C library ABI declared by a Linux artifact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum LinuxLibc {
    Gnu,
    Musl,
    Static,
}

impl LinuxLibc {
    /// Canonical string representation.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Gnu => "gnu",
            Self::Musl => "musl",
            Self::Static => "static",
        }
    }

    /// Parses `"gnu"`, `"musl"`, or `"static"`.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "gnu" => Some(Self::Gnu),
            "musl" => Some(Self::Musl),
            "static" => Some(Self::Static),
            _ => None,
        }
    }
}

impl fmt::Display for LinuxLibc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Numeric `major.minor[.patch]` OS or glibc version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct OsVersion {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl OsVersion {
    /// Parses `X.Y` or `X.Y.Z` into an [`OsVersion`].
    pub fn parse(text: &str) -> Option<Self> {
        let mut parts = text.trim().split('.');
        let major: u32 = parts.next()?.parse().ok()?;
        let minor: u32 = parts.next()?.parse().ok()?;
        let patch: u32 = match parts.next() {
            Some(p) => p.parse().ok()?,
            None => 0,
        };
        if parts.next().is_some() {
            return None;
        }
        Some(Self {
            major,
            minor,
            patch,
        })
    }
}

impl fmt::Display for OsVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// Supported archive container formats for `layout = "archive"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ArchiveFormat {
    TarGz,
    Zip,
}

impl ArchiveFormat {
    /// Canonical string representation.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::TarGz => "tar.gz",
            Self::Zip => "zip",
        }
    }

    /// Parses `"tar.gz"` or `"zip"`.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "tar.gz" => Some(Self::TarGz),
            "zip" => Some(Self::Zip),
            _ => None,
        }
    }
}

impl fmt::Display for ArchiveFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Installation layout implemented without executing downloaded files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Layout {
    SingleBinary,
    Archive(ArchiveFormat),
    /// An npm package tree from a `package-lock.json` v3, each package
    /// pinned by its SHA-512 integrity ([`NpmLockDecl`]).
    NpmLock,
    /// A nodejs.org release tarball, reduced to the runtime itself
    /// ([`NODE_TARBALL_FILES`]): a private Node for a script agent.
    NodeTarball,
}

/// What a `node-tarball` artifact installs, relative to its `dest`. The
/// bundled `npm`, `npx` and `corepack` are left out: an agent's object
/// carries no package manager.
pub const NODE_TARBALL_FILES: &[&str] = &["bin/node", "LICENSE"];

impl Layout {
    /// Layout tag (`"single-binary"` or `"archive"`).
    pub fn layout_str(&self) -> &'static str {
        match self {
            Self::SingleBinary => "single-binary",
            Self::Archive(_) => "archive",
            Self::NpmLock => "npm-lock",
            Self::NodeTarball => "node-tarball",
        }
    }

    /// Archive format if `Archive`.
    pub fn archive_format(&self) -> Option<ArchiveFormat> {
        match self {
            Self::SingleBinary | Self::NpmLock | Self::NodeTarball => None,
            Self::Archive(fmt) => Some(*fmt),
        }
    }
}

/// One downloadable artifact pinned for a recipe platform.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ArtifactDecl {
    pub url: String,
    /// Normalized lowercase `"sha256:<64-hex>"`.
    pub sha256: String,
    pub layout: Layout,
    /// Relative destination inside the object (required for `single-binary`,
    /// optional extraction subdir for `archive`).
    pub dest: Option<String>,
    pub arch: CpuArch,
    pub min_os: OsVersion,
    pub libc: Option<LinuxLibc>,
    /// macOS only: replace each Mach-O's signature after the published digest
    /// verifies (`add-agent-adhoc-resign` D2). Absent, the artifact is
    /// published as downloaded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub macos_signature: Option<MacosSignature>,
    /// The package tree of an `npm-lock` artifact, already narrowed to this
    /// platform. Its `url` is then the registry every package comes from,
    /// and its `sha256` is [`NpmLockDecl::digest`], computed, not declared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub npm: Option<NpmLockDecl>,
    /// Archive-relative regular files omitted from a tar.gz object.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub omit_files: Vec<String>,
}

/// The packages of an `npm-lock` artifact (`add-claude-agent-recipe`): the
/// entries of a `package-lock.json` v3 that this platform installs, in
/// lockfile order. Each is downloaded from the artifact's registry, checked
/// against its SHA-512 integrity, and unpacked at its lockfile path under
/// the artifact's `dest`. Nothing from a package runs.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct NpmLockDecl {
    pub packages: Vec<NpmPackageDecl>,
}

/// One installed package of an [`NpmLockDecl`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct NpmPackageDecl {
    /// Lockfile path, such as `node_modules/@scope/name` or
    /// `node_modules/a/node_modules/b`.
    pub path: String,
    /// The tarball, under the artifact's registry.
    pub url: String,
    /// `sha512-<base64>`, as the lockfile records it.
    pub integrity: String,
    /// Commands linked into `node_modules/.bin`, name to path inside the
    /// package; only for a top-level package.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub bin: BTreeMap<String, String>,
    /// The lockfile marked an install script, and the recipe lists the
    /// package in `omit_install_scripts`: it is installed without it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub install_script_omitted: bool,
}

impl NpmLockDecl {
    /// `sha256:<hex>` over the canonical package list: the artifact's digest
    /// in the object id and recipe digest, and what materialization checks
    /// a recorded list against.
    pub fn digest(&self) -> String {
        let mut h = Sha256::new();
        h.update(b"devcroft-npm-lock-v1");
        feed_u32(&mut h, self.packages.len() as u32);
        for p in &self.packages {
            feed_str(&mut h, &p.path);
            feed_str(&mut h, &p.url);
            feed_str(&mut h, &p.integrity);
            feed_u32(&mut h, p.bin.len() as u32);
            for (name, rel) in &p.bin {
                feed_str(&mut h, name);
                feed_str(&mut h, rel);
            }
            h.update([u8::from(p.install_script_omitted)]);
        }
        let hex: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
        format!("sha256:{hex}")
    }
}

impl NpmPackageDecl {
    /// The 64 bytes of its `sha512-` integrity.
    pub fn sha512(&self) -> Option<[u8; 64]> {
        use base64::Engine as _;
        let b64 = self.integrity.strip_prefix("sha512-")?;
        let raw = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
        raw.try_into().ok()
    }

    /// The package's name (`@scope/name` or `name`): the last
    /// `node_modules/` segment of its path.
    pub fn name(&self) -> &str {
        self.path
            .rsplit_once("node_modules/")
            .map(|(_, n)| n)
            .unwrap_or(&self.path)
    }

    /// Whether it sits directly under `node_modules`, where npm links bins.
    pub fn is_top_level(&self) -> bool {
        self.path
            .strip_prefix("node_modules/")
            .is_some_and(|rest| !rest.contains("/node_modules/"))
    }
}

/// What `macos_signature` asks for. The only value is `adhoc`: an ad-hoc
/// signature without the hardened runtime, written by devcroft
/// ([`crate::macho::adhoc`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MacosSignature {
    Adhoc,
}

impl MacosSignature {
    /// Parse the recipe value.
    pub fn parse(s: &str) -> Option<Self> {
        (s == "adhoc").then_some(Self::Adhoc)
    }

    /// The recipe value.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Adhoc => "adhoc",
        }
    }
}

impl ArtifactDecl {
    /// Raw 64-character lowercase hex digest without the `sha256:` prefix.
    pub fn sha256_hex(&self) -> &str {
        self.sha256.strip_prefix("sha256:").unwrap_or(&self.sha256)
    }
}

/// Recipe entrypoints executed inside the sandbox by absolute path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntrypointsDecl {
    pub interactive: Vec<String>,
    pub acp: Option<Vec<String>>,
}

/// Sandbox runtime requirements, either global or merged for one platform.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RequiresDecl {
    pub runtime_env: Vec<String>,
    pub procfs: bool,
    pub loopback_any: bool,
    pub commands: Vec<String>,
    /// Host system data the agent's runtime reads, by name from
    /// [`SYSTEM_DATA`]; macOS platform tables only. Each becomes a read-only
    /// grant with origin `agent:<recipe>`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub system_data: Vec<String>,
    /// Variables the agent reads as its temporary directory, each set at
    /// launch to the session's own `TMPDIR` by the keeper
    /// (`add-claude-agent-recipe` 1.3). A recipe names the variable, never a
    /// value: the sandbox's temp directory differs per sandbox on macOS, and
    /// a tool that creates a fixed `/tmp/...` path outside the redirect
    /// library (Claude Code, a Bun binary) needs it moved there.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub temp_env: Vec<String>,
    /// Variables the agent reads as the path of its `bash`; macOS platform
    /// tables only (`add-agent-bash-shell` D1). Declaring one also says that
    /// the agent needs a `bash`. A recipe names the variable, never the path.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shell_env: Vec<String>,
}

/// The closed list of host system data a recipe may name in
/// `requires.<macos-platform>.system_data`, with the path each grants
/// read-only. A recipe names data, never a path, so a user recipe can't
/// widen the policy to an arbitrary host directory.
///
/// `icu`: the data file of `/usr/lib/libicucore.A.dylib`, which the baseline
/// already grants. A runtime that links the system ICU (Bun, for one) fails
/// in `Intl.Segmenter` without it.
///
/// `locale`: the locale tables `libSystem`'s `setlocale` reads. Without
/// them a named locale other than `C` fails: `initdb --locale=en_US.UTF-8`
/// calls it invalid (measured 2026-12-13, macOS 15.8.3).
/// The tables are the host's: collation and character classes follow the
/// host's macOS version, not a closure. Every macOS sandbox already reads
/// them for its session locale (origin `env:locale`, `add-session-locale`),
/// so naming it adds only the recipe's own attribution.
pub const SYSTEM_DATA: &[(&str, &str)] =
    &[("icu", "/usr/share/icu"), ("locale", "/usr/share/locale")];

/// The path [`SYSTEM_DATA`] grants for `name`.
pub fn system_data_path(name: &str) -> Option<&'static str> {
    SYSTEM_DATA
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, path)| *path)
}

/// Broker declaration inside `[auth.<mode>.broker]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthBrokerDecl {
    pub host: String,
    pub header: String,
    pub env: String,
    pub endpoint_env: String,
    pub placeholder: Option<String>,
    /// For an agent that takes its endpoint only as an argument (Codex
    /// 0.177.4: `-c openai_base_url=…`): appended to the entrypoint by
    /// `agent run`, each `{endpoint}` replaced by the broker URL the
    /// sandbox's `endpoint_env` holds (`add-agent-recipe-matrix` D3).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub endpoint_args: Vec<String>,
    /// For an agent that takes its endpoint only from its own JSON
    /// configuration (pi 1.11.0: `models.json`), keyed
    /// `<relative-path>#/<json-pointer>` like [`LoadedRecipe::home_json`].
    /// Each `{endpoint}` in a value is the broker URL. Unlike `home_json`,
    /// `up` replaces what is there: the URL holds the proxy's port, which is
    /// new each time it starts (`add-agent-recipe-matrix` D11).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub endpoint_json: BTreeMap<String, String>,
    /// For an agent that asks before it uses a key it finds in its
    /// environment (Claude Code): where it records the keys it was told to
    /// use. `up` puts this mode's placeholder there (`add-claude-agent-recipe`
    /// 1.4), since the placeholder is new each time the proxy starts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approve_placeholder: Option<PlaceholderApproval>,
}

/// [`AuthBrokerDecl::approve_placeholder`]: the JSON array, as
/// `<relative-path>#/<json-pointer>` under the sandbox `HOME`, and how many
/// trailing characters of the placeholder the agent compares.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaceholderApproval {
    pub json_key: String,
    pub chars: u32,
}

/// The largest [`PlaceholderApproval::chars`] a recipe may declare.
pub const MAX_APPROVE_PLACEHOLDER_CHARS: u32 = 64;

/// The placeholder in [`AuthBrokerDecl::endpoint_args`] and
/// [`AuthBrokerDecl::endpoint_json`].
pub const ENDPOINT_PLACEHOLDER: &str = "{endpoint}";

/// Prefix of an entrypoint argument that names a file in the agent's own
/// object: `{object}/<path>` becomes that file's absolute path at launch.
/// An interpreter's script needs it, because a session's working directory
/// is the project, not the object.
pub const OBJECT_PLACEHOLDER: &str = "{object}";

/// The object-relative path of a `{object}/<path>` entrypoint argument;
/// `None` for a literal argument.
pub fn object_argument(arg: &str) -> Option<&str> {
    arg.strip_prefix(OBJECT_PLACEHOLDER)?.strip_prefix('/')
}

/// Platform-scoped authentication state kept under sandbox `HOME`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AuthStateDecl {
    pub paths: Vec<String>,
    pub json_keys: Vec<String>,
}

/// One supported authentication mode of a recipe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthModeDecl {
    /// When `None`, this mode applies to every platform the recipe ships.
    pub platforms: Option<Vec<String>>,
    pub broker: Option<AuthBrokerDecl>,
    pub state: BTreeMap<String, AuthStateDecl>,
}

impl AuthModeDecl {
    /// Whether this mode applies to `platform`.
    pub fn supports_platform(&self, platform: &str) -> bool {
        match &self.platforms {
            None => true,
            Some(list) => list.iter().any(|p| p == platform),
        }
    }
}

/// A parsed and validated agent recipe (multi-platform).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedRecipe {
    pub source: RecipeSource,
    pub schema_version: u32,
    pub name: String,
    pub version: String,
    pub acp: bool,
    pub state_paths: Vec<String>,
    pub reserved_env: Vec<String>,
    pub hosts: Vec<String>,
    pub default_auth: String,
    pub components: BTreeMap<String, String>,
    pub entrypoints: EntrypointsDecl,
    pub launch_env: BTreeMap<String, String>,
    /// `[launch.home_json]`: settings `up` writes into the sandbox `HOME`
    /// where they are absent, keyed `<relative-path>#/<json-pointer>`.
    pub home_json: BTreeMap<String, serde_json::Value>,
    /// `[launch] args`: literal arguments `agent run` puts after the
    /// interactive entrypoint, before the broker's `endpoint_args` and the
    /// user's own.
    pub launch_args: Vec<String>,
    pub requires: RequiresDecl,
    pub requires_by_platform: BTreeMap<String, RequiresDecl>,
    pub auth: BTreeMap<String, AuthModeDecl>,
    pub platforms: BTreeMap<String, Vec<ArtifactDecl>>,
}

/// A recipe resolved for one concrete target platform and authentication mode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedRecipe {
    pub source: RecipeSource,
    pub name: String,
    pub version: String,
    pub platform: String,
    pub acp: bool,
    pub components: BTreeMap<String, String>,
    pub entrypoints: EntrypointsDecl,
    pub state_paths: Vec<String>,
    pub reserved_env: Vec<String>,
    pub launch_env: BTreeMap<String, String>,
    /// [`LoadedRecipe::home_json`]. Omitted when empty, so a `Meta` written
    /// before the field still reads.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub home_json: BTreeMap<String, serde_json::Value>,
    /// [`LoadedRecipe::launch_args`]. Omitted when empty, so a `Meta` written
    /// before the field still reads.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub launch_args: Vec<String>,
    pub requires: RequiresDecl,
    pub hosts: Vec<String>,
    pub auth_mode: String,
    pub auth: AuthModeDecl,
    pub artifacts: Vec<ArtifactDecl>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRecipe {
    schema_version: u32,
    name: String,
    version: String,
    #[serde(default)]
    acp: bool,
    #[serde(default)]
    state_paths: Vec<String>,
    #[serde(default)]
    reserved_env: Vec<String>,
    #[serde(default)]
    hosts: Vec<String>,
    default_auth: String,
    components: BTreeMap<String, String>,
    entrypoints: RawEntrypoints,
    #[serde(default)]
    launch: RawLaunch,
    #[serde(default)]
    requires: toml::Table,
    auth: BTreeMap<String, RawAuthMode>,
    platforms: BTreeMap<String, RawPlatform>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawEntrypoints {
    interactive: Vec<String>,
    acp: Option<Vec<String>>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawLaunch {
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    home_json: BTreeMap<String, toml::Value>,
    #[serde(default)]
    args: Vec<String>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawRequiresFields {
    #[serde(default)]
    runtime_env: Vec<String>,
    #[serde(default)]
    procfs: bool,
    #[serde(default)]
    loopback_any: bool,
    #[serde(default)]
    commands: Vec<String>,
    #[serde(default)]
    system_data: Vec<String>,
    #[serde(default)]
    temp_env: Vec<String>,
    #[serde(default)]
    shell_env: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAuthMode {
    platforms: Option<Vec<String>>,
    broker: Option<RawAuthBroker>,
    #[serde(default)]
    state: BTreeMap<String, RawAuthState>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAuthBroker {
    host: String,
    header: String,
    env: String,
    endpoint_env: String,
    placeholder: Option<String>,
    #[serde(default)]
    endpoint_args: Option<Vec<String>>,
    endpoint_json: Option<BTreeMap<String, String>>,
    approve_placeholder: Option<String>,
    approve_placeholder_chars: Option<u32>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawAuthState {
    #[serde(default)]
    paths: Vec<String>,
    #[serde(default)]
    json_keys: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPlatform {
    artifacts: Vec<RawArtifact>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawArtifact {
    url: String,
    sha256: Option<String>,
    /// `npm-lock` only: the lockfile's `packages` entries.
    packages: Option<Vec<RawNpmPackage>>,
    /// `npm-lock` only: lockfile paths whose install script is omitted.
    #[serde(default)]
    omit_install_scripts: Vec<String>,
    layout: String,
    archive_format: Option<String>,
    dest: Option<String>,
    arch: String,
    min_os: String,
    libc: Option<String>,
    macos_signature: Option<String>,
    #[serde(default)]
    omit_files: Vec<String>,
}

/// One `packages` entry of an `npm-lock` artifact, with the lockfile's own
/// field names.
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RawNpmPackage {
    path: String,
    resolved: String,
    integrity: String,
    #[serde(default)]
    bin: BTreeMap<String, String>,
    #[serde(default)]
    os: Vec<String>,
    #[serde(default)]
    cpu: Vec<String>,
    #[serde(default)]
    libc: Vec<String>,
    #[serde(default)]
    optional: bool,
    #[serde(default)]
    has_install_script: bool,
    #[serde(default)]
    link: bool,
}

fn cfg_err(source: &RecipeSource, detail: impl fmt::Display) -> AgentPackageError {
    AgentPackageError::Config(format!("{}: {detail}", source.display_label()))
}

/// Validates a recipe name (`^[a-z0-9][a-z0-9-]*$`).
pub fn is_valid_recipe_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_lowercase() || first.is_ascii_digit())
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Validates a relative path consisting only of non-empty normal components.
pub fn is_safe_rel_path(path: &str) -> bool {
    if path.is_empty() || path.contains('\0') || path.contains('\\') {
        return false;
    }
    let p = Path::new(path);
    if p.is_absolute() {
        return false;
    }
    let mut count = 0usize;
    for comp in p.components() {
        match comp {
            Component::Normal(_) => count += 1,
            Component::CurDir
            | Component::ParentDir
            | Component::RootDir
            | Component::Prefix(_) => return false,
        }
    }
    count > 0
}

/// Parses and strictly validates a recipe TOML string.
pub fn parse_recipe(text: &str, source: RecipeSource) -> Result<LoadedRecipe, AgentPackageError> {
    let raw: RawRecipe = toml::from_str(text).map_err(|e| cfg_err(&source, e))?;

    if raw.schema_version != RECIPE_SCHEMA_VERSION {
        return Err(cfg_err(
            &source,
            format!(
                "unsupported schema_version {} (expected {})",
                raw.schema_version, RECIPE_SCHEMA_VERSION
            ),
        ));
    }
    if !is_valid_recipe_name(&raw.name) {
        return Err(cfg_err(
            &source,
            format!(
                "invalid recipe name {:?}: expected one lowercase component matching `[a-z0-9][a-z0-9-]*`",
                raw.name
            ),
        ));
    }
    if raw.version.is_empty()
        || raw.version.contains('/')
        || raw.version.contains('\\')
        || raw.version.contains("..")
        || raw.version.contains('\0')
        || raw.version.chars().any(char::is_whitespace)
    {
        return Err(cfg_err(
            &source,
            format!("invalid recipe version {:?}", raw.version),
        ));
    }
    if raw.components.is_empty() {
        return Err(cfg_err(
            &source,
            "components must declare at least one entry",
        ));
    }
    for (comp, ver) in &raw.components {
        if comp.is_empty() || ver.is_empty() {
            return Err(cfg_err(
                &source,
                format!("components entry `{comp}` = `{ver}` must be non-empty"),
            ));
        }
    }

    for sp in &raw.state_paths {
        if !is_safe_rel_path(sp) {
            return Err(cfg_err(
                &source,
                format!(
                    "state_paths entry {sp:?} must be a relative path under HOME without `.` or `..`"
                ),
            ));
        }
    }

    validate_entrypoint(&source, "interactive", &raw.entrypoints.interactive)?;
    if let Some(acp_ep) = &raw.entrypoints.acp {
        validate_entrypoint(&source, "acp", acp_ep)?;
    }

    let mut hosts = Vec::with_capacity(raw.hosts.len());
    for host in &raw.hosts {
        if !is_bare_host(host) {
            return Err(cfg_err(
                &source,
                format!(
                    "hosts entry {host:?} must be a bare host name without scheme, port, path, or wildcard"
                ),
            ));
        }
        let lower = host.to_ascii_lowercase();
        if !hosts.contains(&lower) {
            hosts.push(lower);
        }
    }
    hosts.sort();

    for var in &raw.reserved_env {
        if !is_env_var_name(var) {
            return Err(cfg_err(
                &source,
                format!("reserved_env entry {var:?} is not a valid environment variable name"),
            ));
        }
    }

    let (requires, requires_by_platform) = parse_requires(&source, &raw.requires)?;

    let mut runtime_env_all: BTreeSet<&str> =
        requires.runtime_env.iter().map(String::as_str).collect();
    for req in requires_by_platform.values() {
        for var in &req.runtime_env {
            runtime_env_all.insert(var.as_str());
        }
    }

    if raw.platforms.is_empty() {
        return Err(cfg_err(
            &source,
            "platforms must declare at least one target platform",
        ));
    }
    let mut platforms = BTreeMap::new();
    for (plat_name, plat) in raw.platforms {
        if plat_name.is_empty() || plat_name.contains('/') || plat_name.contains('\0') {
            return Err(cfg_err(
                &source,
                format!("invalid platform name {plat_name:?}"),
            ));
        }
        if plat.artifacts.is_empty() {
            return Err(cfg_err(
                &source,
                format!("platforms.{plat_name}.artifacts must not be empty"),
            ));
        }
        let mut parsed_artifacts = Vec::with_capacity(plat.artifacts.len());
        for art in plat.artifacts {
            parsed_artifacts.push(parse_artifact(&source, &plat_name, art)?);
        }
        parsed_artifacts.sort();
        platforms.insert(plat_name, parsed_artifacts);
    }

    if raw.auth.is_empty() {
        return Err(cfg_err(&source, "auth must declare at least one mode"));
    }
    let mut auth = BTreeMap::new();
    let mut broker_vars: BTreeSet<String> = BTreeSet::new();
    for (mode, raw_mode) in raw.auth {
        if mode.is_empty() || mode.chars().any(char::is_whitespace) {
            return Err(cfg_err(&source, format!("invalid auth mode name {mode:?}")));
        }
        if let Some(ref plist) = raw_mode.platforms {
            if plist.is_empty() {
                return Err(cfg_err(
                    &source,
                    format!("auth.{mode}.platforms must not be empty when specified"),
                ));
            }
            for p in plist {
                if !platforms.contains_key(p) {
                    return Err(cfg_err(
                        &source,
                        format!("auth.{mode}.platforms references undeclared platform `{p}`"),
                    ));
                }
            }
        }
        let broker = match raw_mode.broker {
            None => None,
            Some(b) => {
                if !is_bare_host(&b.host) {
                    return Err(cfg_err(
                        &source,
                        format!(
                            "auth.{mode}.broker.host {:?} must be a bare host name",
                            b.host
                        ),
                    ));
                }
                if b.header.is_empty() || !b.header.bytes().all(is_header_name_byte) {
                    return Err(cfg_err(
                        &source,
                        format!(
                            "auth.{mode}.broker.header {:?} is not a valid HTTP header name",
                            b.header
                        ),
                    ));
                }
                for (field, var) in [("env", &b.env), ("endpoint_env", &b.endpoint_env)] {
                    if !is_env_var_name(var) {
                        return Err(cfg_err(
                            &source,
                            format!(
                                "auth.{mode}.broker.{field} {var:?} is not a valid environment variable name"
                            ),
                        ));
                    }
                    let upper = var.to_ascii_uppercase();
                    if RESERVED_VARS.contains(&upper.as_str()) || upper.starts_with("DEVCROFT_") {
                        return Err(cfg_err(
                            &source,
                            format!("auth.{mode}.broker.{field} `{var}` is reserved by devcroft"),
                        ));
                    }
                    broker_vars.insert(var.clone());
                }
                if b.env == b.endpoint_env {
                    return Err(cfg_err(
                        &source,
                        format!(
                            "auth.{mode}.broker.endpoint_env `{}` matches broker.env",
                            b.endpoint_env
                        ),
                    ));
                }
                if let Some(ref fmt) = b.placeholder {
                    nono_proxy::token::PhantomTemplate::parse_route(fmt).map_err(|e| {
                        cfg_err(&source, format!("auth.{mode}.broker.placeholder: {e}"))
                    })?;
                }
                let endpoint_args = match b.endpoint_args {
                    None => Vec::new(),
                    Some(args) => {
                        if args.is_empty() || !args.iter().any(|a| a.contains(ENDPOINT_PLACEHOLDER))
                        {
                            return Err(cfg_err(
                                &source,
                                format!(
                                    "auth.{mode}.broker.endpoint_args must name \
                                     `{ENDPOINT_PLACEHOLDER}` in at least one argument"
                                ),
                            ));
                        }
                        if let Some(bad) = args.iter().find(|a| a.is_empty() || a.contains('\0')) {
                            return Err(cfg_err(
                                &source,
                                format!(
                                    "auth.{mode}.broker.endpoint_args has an empty or NUL \
                                     argument {bad:?}"
                                ),
                            ));
                        }
                        args
                    }
                };
                let endpoint_json = b.endpoint_json.unwrap_or_default();
                for (key, value) in &endpoint_json {
                    let field = format!("auth.{mode}.broker.endpoint_json");
                    validate_home_json_key(&source, &field, key, &raw.state_paths)?;
                    if !value.contains(ENDPOINT_PLACEHOLDER) || value.contains('\0') {
                        return Err(cfg_err(
                            &source,
                            format!(
                                "{field} `{key}` must name `{ENDPOINT_PLACEHOLDER}` and hold no \
                                 NUL; a fixed value goes in `launch.home_json`"
                            ),
                        ));
                    }
                }
                let approve_placeholder = match (b.approve_placeholder, b.approve_placeholder_chars)
                {
                    (None, None) => None,
                    (Some(json_key), Some(chars)) => {
                        validate_home_json_key(
                            &source,
                            &format!("auth.{mode}.broker.approve_placeholder"),
                            &json_key,
                            &raw.state_paths,
                        )?;
                        if !(1..=MAX_APPROVE_PLACEHOLDER_CHARS).contains(&chars) {
                            return Err(cfg_err(
                                &source,
                                format!(
                                    "auth.{mode}.broker.approve_placeholder_chars must be \
                                         between 1 and {MAX_APPROVE_PLACEHOLDER_CHARS}, not {chars}"
                                ),
                            ));
                        }
                        Some(PlaceholderApproval { json_key, chars })
                    }
                    _ => {
                        return Err(cfg_err(
                            &source,
                            format!(
                                "auth.{mode}.broker.approve_placeholder and \
                                     approve_placeholder_chars must be declared together"
                            ),
                        ));
                    }
                };
                Some(AuthBrokerDecl {
                    host: b.host.to_ascii_lowercase(),
                    header: b.header,
                    env: b.env,
                    endpoint_env: b.endpoint_env,
                    placeholder: b.placeholder,
                    endpoint_args,
                    endpoint_json,
                    approve_placeholder,
                })
            }
        };

        let mut state = BTreeMap::new();
        for (st_plat, st) in raw_mode.state {
            if !platforms.contains_key(&st_plat) {
                return Err(cfg_err(
                    &source,
                    format!(
                        "auth.{mode}.state.{st_plat} references undeclared platform `{st_plat}`"
                    ),
                ));
            }
            for p in &st.paths {
                if !is_safe_rel_path(p) {
                    return Err(cfg_err(
                        &source,
                        format!(
                            "auth.{mode}.state.{st_plat}.paths entry {p:?} must be a safe relative path"
                        ),
                    ));
                }
            }
            for jk in &st.json_keys {
                validate_json_key(
                    &source,
                    &format!("auth.{mode}.state.{st_plat}.json_keys"),
                    jk,
                )?;
            }
            state.insert(
                st_plat,
                AuthStateDecl {
                    paths: st.paths,
                    json_keys: st.json_keys,
                },
            );
        }

        auth.insert(
            mode,
            AuthModeDecl {
                platforms: raw_mode.platforms,
                broker,
                state,
            },
        );
    }

    let Some(default_decl) = auth.get(&raw.default_auth) else {
        return Err(cfg_err(
            &source,
            format!(
                "default_auth `{}` is not declared under [auth]",
                raw.default_auth
            ),
        ));
    };
    for plat in platforms.keys() {
        if !default_decl.supports_platform(plat) {
            return Err(cfg_err(
                &source,
                format!(
                    "default_auth `{}` is not available on shipped platform `{plat}`",
                    raw.default_auth
                ),
            ));
        }
    }

    for var in raw.launch.env.keys() {
        if !is_env_var_name(var) {
            return Err(cfg_err(
                &source,
                format!("launch.env key {var:?} is not a valid environment variable name"),
            ));
        }
        let upper = var.to_ascii_uppercase();
        if LAUNCH_FORBIDDEN_EXACT.contains(&upper.as_str())
            || LAUNCH_FORBIDDEN_PREFIXES
                .iter()
                .any(|pfx| upper.starts_with(pfx))
        {
            return Err(cfg_err(&source, format!("launch.env may not set `{var}`")));
        }
        if raw.reserved_env.contains(var) {
            return Err(cfg_err(
                &source,
                format!("launch.env `{var}` collides with reserved_env"),
            ));
        }
        if runtime_env_all.contains(var.as_str()) {
            return Err(cfg_err(
                &source,
                format!("launch.env `{var}` collides with requires.runtime_env"),
            ));
        }
        if broker_vars.contains(var) {
            return Err(cfg_err(
                &source,
                format!("launch.env `{var}` collides with auth broker variable"),
            ));
        }
    }

    let temp_env_all: BTreeSet<&str> = requires
        .temp_env
        .iter()
        .chain(requires_by_platform.values().flat_map(|r| &r.temp_env))
        .map(String::as_str)
        .collect();
    // Parsed from platform tables only.
    let shell_env_all: BTreeSet<&str> = requires_by_platform
        .values()
        .flat_map(|r| &r.shell_env)
        .map(String::as_str)
        .collect();
    let devcroft_set = temp_env_all
        .iter()
        .map(|v| ("temp_env", *v))
        .chain(shell_env_all.iter().map(|v| ("shell_env", *v)));
    for (field, var) in devcroft_set {
        let clash = if raw.launch.env.contains_key(var) {
            Some("launch.env")
        } else if raw.reserved_env.iter().any(|r| r == var) {
            Some("reserved_env")
        } else if runtime_env_all.contains(var) {
            Some("requires.runtime_env")
        } else if broker_vars.iter().any(|b| b == var) {
            Some("an auth broker variable")
        } else if field == "shell_env" && temp_env_all.contains(var) {
            Some("requires.temp_env")
        } else {
            None
        };
        if let Some(what) = clash {
            return Err(cfg_err(
                &source,
                format!("requires {field} `{var}` collides with {what}"),
            ));
        }
    }

    let mut home_json = BTreeMap::new();
    for (key, value) in raw.launch.home_json {
        validate_home_json_key(&source, "launch.home_json", &key, &raw.state_paths)?;
        let value = match value {
            toml::Value::String(v) => serde_json::Value::String(v),
            toml::Value::Integer(v) => serde_json::Value::from(v),
            toml::Value::Boolean(v) => serde_json::Value::Bool(v),
            _ => {
                return Err(cfg_err(
                    &source,
                    format!("launch.home_json `{key}` must be a string, integer or boolean"),
                ));
            }
        };
        home_json.insert(key, value);
    }

    validate_endpoint_json_overlap(&source, &auth, &home_json)?;

    // Literal arguments: the broker endpoint has its own field, which `agent
    // run` fills in from the sandbox (`endpoint_args`).
    if let Some(bad) = raw
        .launch
        .args
        .iter()
        .find(|a| a.is_empty() || a.contains('\0') || a.contains(ENDPOINT_PLACEHOLDER))
    {
        return Err(cfg_err(
            &source,
            format!(
                "launch.args has an empty, NUL-bearing or `{ENDPOINT_PLACEHOLDER}` argument {bad:?}; \
                 a broker endpoint goes in `auth.<mode>.broker.endpoint_args`"
            ),
        ));
    }

    Ok(LoadedRecipe {
        source,
        schema_version: raw.schema_version,
        name: raw.name,
        version: raw.version,
        acp: raw.acp,
        state_paths: raw.state_paths,
        reserved_env: raw.reserved_env,
        hosts,
        default_auth: raw.default_auth,
        components: raw.components,
        entrypoints: EntrypointsDecl {
            interactive: raw.entrypoints.interactive,
            acp: raw.entrypoints.acp,
        },
        launch_env: raw.launch.env,
        home_json,
        launch_args: raw.launch.args,
        requires,
        requires_by_platform,
        auth,
        platforms,
    })
}

fn validate_entrypoint(
    source: &RecipeSource,
    name: &str,
    argv: &[String],
) -> Result<(), AgentPackageError> {
    if argv.is_empty() {
        return Err(cfg_err(
            source,
            format!("entrypoints.{name} must not be empty"),
        ));
    }
    if !is_safe_rel_path(&argv[0]) {
        return Err(cfg_err(
            source,
            format!(
                "entrypoints.{name} argv[0] {:?} must be a relative path of normal components inside the object",
                argv[0]
            ),
        ));
    }
    for (i, arg) in argv.iter().enumerate() {
        if arg.contains('\0') {
            return Err(cfg_err(
                source,
                format!("entrypoints.{name} contains NUL byte"),
            ));
        }
        if arg.contains(OBJECT_PLACEHOLDER)
            && (i == 0 || !object_argument(arg).is_some_and(is_safe_rel_path))
        {
            return Err(cfg_err(
                source,
                format!(
                    "entrypoints.{name} {arg:?}: `{OBJECT_PLACEHOLDER}` is only valid as                      `{OBJECT_PLACEHOLDER}/<path inside the object>` after argv[0]"
                ),
            ));
        }
    }
    Ok(())
}

fn validate_json_key(
    source: &RecipeSource,
    field: &str,
    spec: &str,
) -> Result<(), AgentPackageError> {
    let Some((rel, pointer)) = spec.split_once('#') else {
        return Err(cfg_err(
            source,
            format!("{field} entry {spec:?} must have `<relative-path>#/<json-pointer>` format"),
        ));
    };
    if !is_safe_rel_path(rel) || !pointer.starts_with('/') || pointer.len() <= 1 {
        return Err(cfg_err(
            source,
            format!("{field} entry {spec:?} has an invalid path or JSON pointer"),
        ));
    }
    Ok(())
}

/// A `<relative-path>#/<json-pointer>` that `up` may write: valid as
/// [`validate_json_key`] wants it, every pointer segment plain (non-empty,
/// no `~` escape), and the file inside one of the recipe's `state_paths`,
/// compared by path component, so a recipe writes only its own state.
fn validate_home_json_key(
    source: &RecipeSource,
    field: &str,
    spec: &str,
    state_paths: &[String],
) -> Result<(), AgentPackageError> {
    validate_json_key(source, field, spec)?;
    let (rel, pointer) = spec.split_once('#').unwrap_or_default();
    if pointer[1..]
        .split('/')
        .any(|seg| seg.is_empty() || seg.contains('~'))
    {
        return Err(cfg_err(
            source,
            format!("{field} entry {spec:?} must use plain, non-empty JSON pointer segments"),
        ));
    }
    if !state_paths
        .iter()
        .any(|sp| std::path::Path::new(rel).starts_with(sp))
    {
        return Err(cfg_err(
            source,
            format!(
                "{field} entry {spec:?} names `{rel}`, which is in none of the recipe's state_paths"
            ),
        ));
    }
    Ok(())
}

/// Refuses an `endpoint_json` whose result would depend on what else `up`
/// writes: a key equal to, above or below another key it sets, or a second
/// auth mode, which would start with the previous mode's dead endpoint still
/// in the agent's file.
fn validate_endpoint_json_overlap(
    source: &RecipeSource,
    auth: &BTreeMap<String, AuthModeDecl>,
    home_json: &BTreeMap<String, serde_json::Value>,
) -> Result<(), AgentPackageError> {
    for (mode, decl) in auth {
        let Some(broker) = decl.broker.as_ref().filter(|b| !b.endpoint_json.is_empty()) else {
            continue;
        };
        if auth.len() > 1 {
            return Err(cfg_err(
                source,
                format!(
                    "auth.{mode}.broker.endpoint_json is only supported in a recipe with one \
                     auth mode"
                ),
            ));
        }
        let keys: Vec<&str> = broker.endpoint_json.keys().map(String::as_str).collect();
        for (i, key) in keys.iter().enumerate() {
            let others = keys[i + 1..]
                .iter()
                .copied()
                .chain(home_json.keys().map(String::as_str))
                .chain(
                    broker
                        .approve_placeholder
                        .as_ref()
                        .map(|a| a.json_key.as_str()),
                );
            for other in others {
                if json_keys_overlap(key, other) {
                    return Err(cfg_err(
                        source,
                        format!(
                            "auth.{mode}.broker.endpoint_json `{key}` overlaps `{other}`, which \
                             `up` also writes"
                        ),
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Whether two `<path>#/<pointer>` keys name the same value of one file, or
/// one names an object holding the other.
fn json_keys_overlap(a: &str, b: &str) -> bool {
    let (Some((file_a, ptr_a)), Some((file_b, ptr_b))) = (a.split_once('#'), b.split_once('#'))
    else {
        return false;
    };
    std::path::Path::new(file_a) == std::path::Path::new(file_b)
        && ptr_a.split('/').zip(ptr_b.split('/')).all(|(x, y)| x == y)
}

fn parse_requires(
    source: &RecipeSource,
    table: &toml::Table,
) -> Result<(RequiresDecl, BTreeMap<String, RequiresDecl>), AgentPackageError> {
    let mut top_table = toml::Table::new();
    let mut per_platform = BTreeMap::new();
    for (k, v) in table {
        if matches!(
            k.as_str(),
            "runtime_env"
                | "procfs"
                | "loopback_any"
                | "commands"
                | "system_data"
                | "temp_env"
                | "shell_env"
        ) {
            top_table.insert(k.clone(), v.clone());
        } else if v.is_table() {
            let sub: RawRequiresFields = v
                .clone()
                .try_into()
                .map_err(|e| cfg_err(source, format!("requires.{k}: {e}")))?;
            let decl = validate_requires_fields(source, &format!("requires.{k}"), sub)?;
            per_platform.insert(k.clone(), decl);
        } else {
            return Err(cfg_err(source, format!("unknown field `requires.{k}`")));
        }
    }
    let raw_top: RawRequiresFields = toml::Value::Table(top_table)
        .try_into()
        .map_err(|e| cfg_err(source, format!("requires: {e}")))?;
    let top = validate_requires_fields(source, "requires", raw_top)?;
    Ok((top, per_platform))
}

fn validate_requires_fields(
    source: &RecipeSource,
    ctx: &str,
    raw: RawRequiresFields,
) -> Result<RequiresDecl, AgentPackageError> {
    for var in &raw.runtime_env {
        if !is_env_var_name(var) {
            return Err(cfg_err(
                source,
                format!("{ctx}.runtime_env entry {var:?} is not a valid environment variable name"),
            ));
        }
        let upper = var.to_ascii_uppercase();
        if PROJECT_SEARCH_PATH_VARS.contains(&upper.as_str()) {
            return Err(cfg_err(
                source,
                format!("{ctx}.runtime_env may not name project search path variable `{var}`"),
            ));
        }
    }
    for cmd in &raw.commands {
        if cmd.is_empty() || cmd.contains('/') || cmd.contains('\0') {
            return Err(cfg_err(
                source,
                format!("{ctx}.commands entry {cmd:?} must be a bare command name"),
            ));
        }
    }
    if !raw.system_data.is_empty() && !ctx.starts_with("requires.macos-") {
        return Err(cfg_err(
            source,
            format!("{ctx}.system_data is macOS-only: declare it under `[requires.macos-<arch>]`"),
        ));
    }
    for name in &raw.system_data {
        if system_data_path(name).is_none() {
            let known: Vec<&str> = SYSTEM_DATA.iter().map(|(n, _)| *n).collect();
            return Err(cfg_err(
                source,
                format!(
                    "{ctx}.system_data entry {name:?} is not one devcroft grants (known: {})",
                    known.join(", ")
                ),
            ));
        }
    }
    for var in &raw.temp_env {
        if !is_env_var_name(var) {
            return Err(cfg_err(
                source,
                format!("{ctx}.temp_env entry {var:?} is not a valid environment variable name"),
            ));
        }
        let upper = var.to_ascii_uppercase();
        if LAUNCH_FORBIDDEN_EXACT.contains(&upper.as_str())
            || LAUNCH_FORBIDDEN_PREFIXES
                .iter()
                .any(|pfx| upper.starts_with(pfx))
            || TEMP_VARS.contains(&upper.as_str())
        {
            return Err(cfg_err(
                source,
                format!("{ctx}.temp_env may not name `{var}`"),
            ));
        }
    }
    if !raw.shell_env.is_empty() && !ctx.starts_with("requires.macos-") {
        return Err(cfg_err(
            source,
            format!("{ctx}.shell_env is macOS-only: declare it under `[requires.macos-<arch>]`"),
        ));
    }
    for var in &raw.shell_env {
        if !is_env_var_name(var) {
            return Err(cfg_err(
                source,
                format!("{ctx}.shell_env entry {var:?} is not a valid environment variable name"),
            ));
        }
        let upper = var.to_ascii_uppercase();
        if LAUNCH_FORBIDDEN_EXACT.contains(&upper.as_str())
            || LAUNCH_FORBIDDEN_PREFIXES
                .iter()
                .any(|pfx| upper.starts_with(pfx))
            || TEMP_VARS.contains(&upper.as_str())
            || SHELL_VARS.contains(&upper.as_str())
            || upper.starts_with(DEVCROFT_PREFIX)
        {
            return Err(cfg_err(
                source,
                format!("{ctx}.shell_env may not name `{var}`"),
            ));
        }
    }
    Ok(RequiresDecl {
        runtime_env: raw.runtime_env,
        procfs: raw.procfs,
        loopback_any: raw.loopback_any,
        commands: raw.commands,
        system_data: raw.system_data,
        temp_env: raw.temp_env,
        shell_env: raw.shell_env,
    })
}

fn parse_artifact(
    source: &RecipeSource,
    platform: &str,
    raw: RawArtifact,
) -> Result<ArtifactDecl, AgentPackageError> {
    if !raw.url.starts_with("https://") || raw.url.len() <= "https://".len() {
        return Err(cfg_err(
            source,
            format!(
                "platforms.{platform}.artifacts url {:?} must use https://",
                raw.url
            ),
        ));
    }
    let is_npm = raw.layout == "npm-lock";
    if !is_npm && (raw.packages.is_some() || !raw.omit_install_scripts.is_empty()) {
        return Err(cfg_err(
            source,
            format!(
                "artifact `{}`: `packages` and `omit_install_scripts` belong to an `npm-lock` artifact",
                raw.url
            ),
        ));
    }
    // An `npm-lock` artifact's digest is computed from its packages below.
    let sha256 = if is_npm {
        if raw.sha256.is_some() {
            return Err(cfg_err(
                source,
                format!(
                    "npm-lock artifact `{}` must not set `sha256`: each package carries its own \
                     integrity, and devcroft computes the artifact's digest from them",
                    raw.url
                ),
            ));
        }
        String::new()
    } else {
        let raw_sha = raw.sha256.as_deref().ok_or_else(|| {
            cfg_err(
                source,
                format!(
                    "artifact `{}` for platform `{platform}` is missing a sha256 checksum",
                    raw.url
                ),
            )
        })?;
        normalize_sha256(raw_sha).ok_or_else(|| {
            cfg_err(
                source,
                format!(
                    "artifact `{}` for platform `{platform}` has invalid sha256 checksum {raw_sha:?}",
                    raw.url
                ),
            )
        })?
    };

    if let Some(ref dest) = raw.dest
        && !is_safe_rel_path(dest)
    {
        return Err(cfg_err(
            source,
            format!(
                "artifact `{}` dest {dest:?} must be a safe relative path",
                raw.url
            ),
        ));
    }

    let layout = match raw.layout.as_str() {
        "single-binary" => {
            if raw.archive_format.is_some() {
                return Err(cfg_err(
                    source,
                    format!(
                        "single-binary artifact `{}` cannot set archive_format",
                        raw.url
                    ),
                ));
            }
            if raw.dest.is_none() {
                return Err(cfg_err(
                    source,
                    format!("single-binary artifact `{}` must set `dest`", raw.url),
                ));
            }
            Layout::SingleBinary
        }
        "archive" => {
            let fmt_str = raw.archive_format.as_deref().ok_or_else(|| {
                cfg_err(
                    source,
                    format!(
                        "archive artifact `{}` must set `archive_format` (`tar.gz` or `zip`)",
                        raw.url
                    ),
                )
            })?;
            let fmt = ArchiveFormat::parse(fmt_str).ok_or_else(|| {
                cfg_err(
                    source,
                    format!(
                        "archive artifact `{}` has unsupported archive_format {fmt_str:?}",
                        raw.url
                    ),
                )
            })?;
            Layout::Archive(fmt)
        }
        "npm-lock" => {
            if raw.archive_format.is_some() {
                return Err(cfg_err(
                    source,
                    format!("npm-lock artifact `{}` cannot set archive_format", raw.url),
                ));
            }
            if raw.dest.is_none() {
                return Err(cfg_err(
                    source,
                    format!(
                        "npm-lock artifact `{}` must set `dest`, the directory its \
                         `node_modules` goes in",
                        raw.url
                    ),
                ));
            }
            Layout::NpmLock
        }
        "node-tarball" => {
            if raw.archive_format.is_some() {
                return Err(cfg_err(
                    source,
                    format!(
                        "node-tarball artifact `{}` cannot set archive_format; it is always `tar.gz`",
                        raw.url
                    ),
                ));
            }
            if raw.dest.is_none() {
                return Err(cfg_err(
                    source,
                    format!(
                        "node-tarball artifact `{}` must set `dest`, the directory `bin/node` goes in",
                        raw.url
                    ),
                ));
            }
            Layout::NodeTarball
        }
        other => {
            return Err(cfg_err(
                source,
                format!("artifact `{}` has unsupported layout {other:?}", raw.url),
            ));
        }
    };

    let arch = CpuArch::parse(&raw.arch).ok_or_else(|| {
        cfg_err(
            source,
            format!("artifact `{}` has unsupported arch {:?}", raw.url, raw.arch),
        )
    })?;
    let min_os = OsVersion::parse(&raw.min_os).ok_or_else(|| {
        cfg_err(
            source,
            format!("artifact `{}` has invalid min_os {:?}", raw.url, raw.min_os),
        )
    })?;
    let libc = match raw.libc {
        Some(ref l) => {
            let parsed = LinuxLibc::parse(l).ok_or_else(|| {
                cfg_err(
                    source,
                    format!("artifact `{}` has unsupported libc {l:?}", raw.url),
                )
            })?;
            if platform.starts_with("macos-") {
                return Err(cfg_err(
                    source,
                    format!("macOS artifact `{}` must not declare `libc`", raw.url),
                ));
            }
            Some(parsed)
        }
        None => {
            if platform.starts_with("linux-") {
                return Err(cfg_err(
                    source,
                    format!(
                        "Linux artifact `{}` must declare `libc` (`gnu`, `musl`, or `static`)",
                        raw.url
                    ),
                ));
            }
            None
        }
    };

    let macos_signature = match raw.macos_signature.as_deref() {
        None => None,
        Some(_) if !platform.starts_with("macos-") => {
            return Err(cfg_err(
                source,
                format!(
                    "artifact `{}` declares `macos_signature` on non-macOS platform `{platform}`",
                    raw.url
                ),
            ));
        }
        Some(value) => Some(MacosSignature::parse(value).ok_or_else(|| {
            cfg_err(
                source,
                format!(
                    "artifact `{}` has unsupported macos_signature {value:?} (only `adhoc`)",
                    raw.url
                ),
            )
        })?),
    };

    let (sha256, npm) = if is_npm {
        let decl = parse_npm_packages(
            source,
            platform,
            &raw.url,
            raw.packages.unwrap_or_default(),
            &raw.omit_install_scripts,
            arch,
            libc,
        )?;
        (decl.digest(), Some(decl))
    } else {
        (sha256, None)
    };

    let mut omit_files = raw.omit_files;
    if !omit_files.is_empty() {
        if layout != Layout::Archive(ArchiveFormat::TarGz)
            || omit_files.iter().any(|path| {
                !is_safe_rel_path(path) || path.split('/').any(|part| matches!(part, "" | "."))
            })
        {
            return Err(cfg_err(
                source,
                format!(
                    "artifact `{}`: omit_files requires exact relative paths in a tar.gz archive",
                    raw.url
                ),
            ));
        }
        omit_files.sort();
        omit_files.dedup();
    }

    Ok(ArtifactDecl {
        url: raw.url,
        sha256,
        layout,
        dest: raw.dest,
        arch,
        min_os,
        libc,
        macos_signature,
        npm,
        omit_files,
    })
}

/// Validates an `npm-lock` artifact's `packages` and keeps the ones this
/// platform installs: a package whose `os`, `cpu` or `libc` excludes it is
/// dropped when `optional`, and refused otherwise (npm's own rules).
fn parse_npm_packages(
    source: &RecipeSource,
    platform: &str,
    registry: &str,
    raw: Vec<RawNpmPackage>,
    omit_install_scripts: &[String],
    arch: CpuArch,
    libc: Option<LinuxLibc>,
) -> Result<NpmLockDecl, AgentPackageError> {
    let ctx = format!("npm-lock artifact `{registry}` for platform `{platform}`");
    if !registry.ends_with('/') {
        return Err(cfg_err(
            source,
            format!("{ctx}: `url` is the registry and must end with `/`"),
        ));
    }
    if raw.is_empty() {
        return Err(cfg_err(source, format!("{ctx} has no `packages`")));
    }
    let npm_os = if platform.starts_with("macos-") {
        "darwin"
    } else {
        "linux"
    };
    let npm_cpu = match arch {
        CpuArch::Aarch64 => "arm64",
        CpuArch::X86_64 => "x64",
    };
    let npm_libc = match libc {
        Some(LinuxLibc::Gnu) => Some("glibc"),
        Some(LinuxLibc::Musl) => Some("musl"),
        _ => None,
    };
    let mut seen = BTreeSet::new();
    let mut bin_names = BTreeSet::new();
    let mut omit_used = BTreeSet::new();
    let mut packages = Vec::new();
    for p in raw {
        let pctx = format!("{ctx}: package `{}`", p.path);
        if !is_npm_lock_path(&p.path) {
            return Err(cfg_err(
                source,
                format!(
                    "{pctx}: path must be `node_modules/<name>`, nested only through `node_modules`"
                ),
            ));
        }
        if !seen.insert(p.path.clone()) {
            return Err(cfg_err(source, format!("{pctx} is listed twice")));
        }
        if p.link {
            return Err(cfg_err(
                source,
                format!("{pctx} is a link to a local directory, not a published package"),
            ));
        }
        let matches = npm_constraint_matches(&p.os, npm_os)
            && npm_constraint_matches(&p.cpu, npm_cpu)
            && (npm_os != "linux"
                || p.libc.is_empty()
                || npm_libc.is_some_and(|l| npm_constraint_matches(&p.libc, l)));
        if !matches {
            if p.optional {
                continue;
            }
            return Err(cfg_err(
                source,
                format!(
                    "{pctx} is required but excludes this platform (os {:?}, cpu {:?}, libc {:?})",
                    p.os, p.cpu, p.libc
                ),
            ));
        }
        let rest = p.resolved.strip_prefix(registry).unwrap_or_default();
        if rest.is_empty()
            || !p.resolved.starts_with("https://")
            || rest.contains(['?', '#', '\\'])
            || rest
                .split('/')
                .any(|c| c.is_empty() || c == "." || c == "..")
        {
            return Err(cfg_err(
                source,
                format!(
                    "{pctx}: `resolved` {:?} must be a tarball under the registry `{registry}`",
                    p.resolved
                ),
            ));
        }
        let install_script_omitted = if p.has_install_script {
            if !omit_install_scripts.contains(&p.path) {
                return Err(cfg_err(
                    source,
                    format!(
                        "{pctx} has an install script, and devcroft never runs one; list it in \
                         `omit_install_scripts` once a qualification shows it works without it"
                    ),
                ));
            }
            omit_used.insert(p.path.clone());
            true
        } else {
            false
        };
        let mut bin = BTreeMap::new();
        for (name, rel) in p.bin {
            let rel = rel.strip_prefix("./").unwrap_or(&rel).to_string();
            let valid_name = !name.is_empty()
                && !name.starts_with('.')
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b));
            if !valid_name || !is_safe_rel_path(&rel) {
                return Err(cfg_err(
                    source,
                    format!(
                        "{pctx}: bin `{name}` = {rel:?} must be a plain name and a path inside the package"
                    ),
                ));
            }
            bin.insert(name, rel);
        }
        let decl = NpmPackageDecl {
            path: p.path,
            url: p.resolved,
            integrity: p.integrity,
            // npm links only a top-level package's commands.
            bin,
            install_script_omitted,
        };
        if decl.sha512().is_none() || decl.integrity.contains(' ') {
            return Err(cfg_err(
                source,
                format!("{pctx}: integrity must be one `sha512-<base64>` value"),
            ));
        }
        let decl = if decl.is_top_level() {
            for name in decl.bin.keys() {
                if !bin_names.insert(name.clone()) {
                    return Err(cfg_err(
                        source,
                        format!("{pctx}: bin `{name}` is also another top-level package's command"),
                    ));
                }
            }
            decl
        } else {
            NpmPackageDecl {
                bin: BTreeMap::new(),
                ..decl
            }
        };
        packages.push(decl);
    }
    for stale in omit_install_scripts {
        if !omit_used.contains(stale) {
            return Err(cfg_err(
                source,
                format!(
                    "{ctx}: `omit_install_scripts` names `{stale}`, which this platform doesn't install with an install script"
                ),
            ));
        }
    }
    Ok(NpmLockDecl { packages })
}

/// npm's rule for one of `os`, `cpu` or `libc`: an empty list allows any
/// value; a `!value` entry excludes that value; any plain entry makes the
/// list an allowlist.
fn npm_constraint_matches(list: &[String], value: &str) -> bool {
    if list.iter().any(|v| v.strip_prefix('!') == Some(value)) {
        return false;
    }
    let allowed: Vec<&String> = list.iter().filter(|v| !v.starts_with('!')).collect();
    allowed.is_empty() || allowed.iter().any(|v| *v == value)
}

/// `node_modules/<name>` repeated, where a name is `pkg` or `@scope/pkg`
/// of plain characters: never `.`, `..`, empty or absolute.
fn is_npm_lock_path(path: &str) -> bool {
    let Some(mut rest) = path.strip_prefix("node_modules/") else {
        return false;
    };
    loop {
        let (name, next) = match rest.find("/node_modules/") {
            Some(i) => (&rest[..i], Some(&rest[i + "/node_modules/".len()..])),
            None => (rest, None),
        };
        let parts: Vec<&str> = name.split('/').collect();
        let ok_part = |s: &str| {
            !s.is_empty()
                && !s.starts_with('.')
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.~".contains(&b))
        };
        let valid = match parts.as_slice() {
            [pkg] => ok_part(pkg),
            [scope, pkg] => scope.strip_prefix('@').is_some_and(ok_part) && ok_part(pkg),
            _ => false,
        };
        if !valid {
            return false;
        }
        match next {
            Some(n) => rest = n,
            None => return true,
        }
    }
}

fn normalize_sha256(raw: &str) -> Option<String> {
    let hex = raw.strip_prefix("sha256:").unwrap_or(raw);
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(format!("sha256:{}", hex.to_ascii_lowercase()))
}

impl LoadedRecipe {
    /// Resolves this recipe for `platform` and `auth_mode` (defaulting to `default_auth`).
    pub fn resolve(
        &self,
        platform: &str,
        auth_mode: Option<&str>,
    ) -> Result<ResolvedRecipe, AgentPackageError> {
        let Some(artifacts) = self.platforms.get(platform) else {
            return Err(AgentPackageError::Config(format!(
                "recipe `{}` ({}) does not support platform `{platform}` (available: {})",
                self.name,
                self.version,
                self.platforms
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        };

        let mode_name = auth_mode.unwrap_or(&self.default_auth);
        let Some(mode_decl) = self.auth.get(mode_name) else {
            return Err(AgentPackageError::Config(format!(
                "recipe `{}` ({}) does not support auth mode `{mode_name}` (available: {})",
                self.name,
                self.version,
                self.auth.keys().cloned().collect::<Vec<_>>().join(", ")
            )));
        };
        if !mode_decl.supports_platform(platform) {
            return Err(AgentPackageError::Config(format!(
                "recipe `{}` ({}) auth mode `{mode_name}` is not available on platform `{platform}`",
                self.name, self.version
            )));
        }

        let mut merged_req = self.requires.clone();
        if let Some(plat_req) = self.requires_by_platform.get(platform) {
            for var in &plat_req.runtime_env {
                if !merged_req.runtime_env.contains(var) {
                    merged_req.runtime_env.push(var.clone());
                }
            }
            merged_req.procfs |= plat_req.procfs;
            merged_req.loopback_any |= plat_req.loopback_any;
            for cmd in &plat_req.commands {
                if !merged_req.commands.contains(cmd) {
                    merged_req.commands.push(cmd.clone());
                }
            }
            for name in &plat_req.system_data {
                if !merged_req.system_data.contains(name) {
                    merged_req.system_data.push(name.clone());
                }
            }
            for var in &plat_req.temp_env {
                if !merged_req.temp_env.contains(var) {
                    merged_req.temp_env.push(var.clone());
                }
            }
            for var in &plat_req.shell_env {
                if !merged_req.shell_env.contains(var) {
                    merged_req.shell_env.push(var.clone());
                }
            }
        }
        merged_req.runtime_env.sort();
        merged_req.commands.sort();
        merged_req.system_data.sort();
        merged_req.temp_env.sort();
        merged_req.shell_env.sort();

        Ok(ResolvedRecipe {
            source: self.source.clone(),
            name: self.name.clone(),
            version: self.version.clone(),
            platform: platform.to_string(),
            acp: self.acp,
            components: self.components.clone(),
            entrypoints: self.entrypoints.clone(),
            state_paths: self.state_paths.clone(),
            reserved_env: self.reserved_env.clone(),
            launch_env: self.launch_env.clone(),
            home_json: self.home_json.clone(),
            launch_args: self.launch_args.clone(),
            requires: merged_req,
            hosts: self.hosts.clone(),
            auth_mode: mode_name.to_string(),
            auth: mode_decl.clone(),
            artifacts: artifacts.clone(),
        })
    }
}

fn feed_u32(h: &mut Sha256, n: u32) {
    h.update(n.to_be_bytes());
}

fn feed_str(h: &mut Sha256, s: &str) {
    feed_u32(h, s.len() as u32);
    h.update(s.as_bytes());
}

fn feed_opt_str(h: &mut Sha256, s: Option<&str>) {
    match s {
        None => h.update([0]),
        Some(v) => {
            h.update([1]);
            feed_str(h, v);
        }
    }
}

fn feed_str_slice(h: &mut Sha256, items: &[String]) {
    feed_u32(h, items.len() as u32);
    for item in items {
        feed_str(h, item);
    }
}

fn feed_artifacts(h: &mut Sha256, artifacts: &[ArtifactDecl]) {
    let mut sorted = artifacts.to_vec();
    sorted.sort();
    feed_u32(h, sorted.len() as u32);
    for art in &sorted {
        feed_opt_str(h, art.dest.as_deref());
        feed_str(h, &art.url);
        feed_str(h, &art.sha256);
        feed_str(h, art.layout.layout_str());
        feed_opt_str(h, art.layout.archive_format().map(|f| f.as_str()));
        feed_str(h, art.arch.as_str());
        feed_str(h, &art.min_os.to_string());
        feed_opt_str(h, art.libc.map(|l| l.as_str()));
        // Fed only when declared, so an artifact without it keeps the
        // object id and recipe digest the previous release recorded.
        if let Some(sig) = art.macos_signature {
            h.update(b"macos_signature");
            feed_str(h, sig.as_str());
        }
        if !art.omit_files.is_empty() {
            h.update(b"omit_files");
            feed_str_slice(h, &art.omit_files);
        }
    }
}

impl LoadedRecipe {
    /// The platforms on which an artifact declares `macos_signature`, so
    /// `agent list` can say the recipe is re-signed there
    /// (`add-agent-adhoc-resign` D6).
    pub fn resigned_platforms(&self) -> Vec<&str> {
        self.platforms
            .iter()
            .filter(|(_, arts)| arts.iter().any(|a| a.macos_signature.is_some()))
            .map(|(p, _)| p.as_str())
            .collect()
    }
}

impl ResolvedRecipe {
    /// Whether any artifact of this platform declares `macos_signature`, so
    /// the published object is re-signed (`add-agent-adhoc-resign`).
    pub fn resigns(&self) -> bool {
        self.artifacts.iter().any(|a| a.macos_signature.is_some())
    }

    /// The one line `up` prints when the agent's object is re-signed
    /// (`add-agent-adhoc-resign` D6), or `None` when it is published as
    /// downloaded.
    pub fn resign_disclosure(&self) -> Option<String> {
        self.resigns().then(|| {
            format!(
                "agent `{}` {} runs re-signed ad-hoc on {}: after its published SHA-256 \
                     verified, devcroft removed the vendor's signature and the hardened runtime \
                     so the exec redirect loads into it (recipe `macos_signature`)",
                self.name, self.version, self.platform
            )
        })
    }

    /// Content-addressed 64-hex object ID identifying the installed package bytes
    /// (independent of policy-only metadata such as `hosts` or `launch.env`).
    pub fn object_id(&self) -> String {
        let mut h = Sha256::new();
        feed_str(&mut h, "devcroft-agent-object-id");
        feed_u32(&mut h, OBJECT_ID_SCHEMA_VERSION);
        feed_str(&mut h, &self.name);
        feed_str(&mut h, &self.version);
        feed_str(&mut h, &self.platform);
        feed_artifacts(&mut h, &self.artifacts);
        h.finalize().iter().map(|b| format!("{b:02x}")).collect()
    }

    /// Content-addressed 64-hex recipe digest covering artifacts AND authority/policy
    /// fields (`hosts`, `launch.env`, `reserved_env`, `requires`, `entrypoints`,
    /// `state_paths`, and resolved `auth` mode).
    pub fn recipe_digest(&self) -> String {
        let mut h = Sha256::new();
        feed_str(&mut h, "devcroft-agent-recipe-digest");
        feed_u32(&mut h, RECIPE_DIGEST_SCHEMA_VERSION);
        feed_str(&mut h, &self.name);
        feed_str(&mut h, &self.version);
        feed_str(&mut h, &self.platform);
        h.update([u8::from(self.acp)]);

        // Sorted components (BTreeMap).
        feed_u32(&mut h, self.components.len() as u32);
        for (k, v) in &self.components {
            feed_str(&mut h, k);
            feed_str(&mut h, v);
        }

        // Artifacts ordered canonically.
        feed_artifacts(&mut h, &self.artifacts);

        // Entrypoints preserve exact argv order.
        feed_str_slice(&mut h, &self.entrypoints.interactive);
        match &self.entrypoints.acp {
            None => h.update([0]),
            Some(ep) => {
                h.update([1]);
                feed_str_slice(&mut h, ep);
            }
        }

        // state_paths and reserved_env sorted canonically.
        let mut state_paths = self.state_paths.clone();
        state_paths.sort();
        feed_str_slice(&mut h, &state_paths);

        let mut reserved = self.reserved_env.clone();
        reserved.sort();
        feed_str_slice(&mut h, &reserved);

        // launch.env (BTreeMap).
        feed_u32(&mut h, self.launch_env.len() as u32);
        for (k, v) in &self.launch_env {
            feed_str(&mut h, k);
            feed_str(&mut h, v);
        }

        // requires.
        let mut req_env = self.requires.runtime_env.clone();
        req_env.sort();
        feed_str_slice(&mut h, &req_env);
        h.update([u8::from(self.requires.procfs)]);
        h.update([u8::from(self.requires.loopback_any)]);
        let mut req_cmds = self.requires.commands.clone();
        req_cmds.sort();
        feed_str_slice(&mut h, &req_cmds);

        // hosts lowercased and sorted.
        let mut hosts: Vec<String> = self.hosts.iter().map(|s| s.to_ascii_lowercase()).collect();
        hosts.sort();
        hosts.dedup();
        feed_str_slice(&mut h, &hosts);

        // Active auth mode.
        feed_str(&mut h, &self.auth_mode);
        match &self.auth.broker {
            None => h.update([0]),
            Some(b) => {
                h.update([1]);
                feed_str(&mut h, &b.host.to_ascii_lowercase());
                feed_str(&mut h, &b.header);
                feed_str(&mut h, &b.env);
                feed_str(&mut h, &b.endpoint_env);
                feed_opt_str(&mut h, b.placeholder.as_deref());
                // Fed only when declared, so a recipe without it keeps
                // its `recipe_digest`.
                if !b.endpoint_args.is_empty() {
                    h.update(b"endpoint_args");
                    feed_str_slice(&mut h, &b.endpoint_args);
                }
                if !b.endpoint_json.is_empty() {
                    h.update(b"endpoint_json");
                    feed_u32(&mut h, b.endpoint_json.len() as u32);
                    for (key, value) in &b.endpoint_json {
                        feed_str(&mut h, key);
                        feed_str(&mut h, value);
                    }
                }
                if let Some(a) = &b.approve_placeholder {
                    h.update(b"approve_placeholder");
                    feed_str(&mut h, &a.json_key);
                    feed_u32(&mut h, a.chars);
                }
            }
        }
        if let Some(st) = self.auth.state.get(&self.platform) {
            h.update([1]);
            let mut st_paths = st.paths.clone();
            st_paths.sort();
            feed_str_slice(&mut h, &st_paths);
            let mut st_keys = st.json_keys.clone();
            st_keys.sort();
            feed_str_slice(&mut h, &st_keys);
        } else {
            h.update([0]);
        }
        // Fed only when declared, so a recipe without it keeps the
        // fingerprint the previous release recorded.
        if !self.requires.system_data.is_empty() {
            h.update(b"system_data");
            feed_str_slice(&mut h, &self.requires.system_data);
        }
        // The same: fed only when declared.
        if !self.requires.temp_env.is_empty() {
            h.update(b"temp_env");
            feed_str_slice(&mut h, &self.requires.temp_env);
        }
        if !self.requires.shell_env.is_empty() {
            h.update(b"shell_env");
            feed_str_slice(&mut h, &self.requires.shell_env);
        }
        if !self.home_json.is_empty() {
            h.update(b"home_json");
            feed_u32(&mut h, self.home_json.len() as u32);
            for (key, value) in &self.home_json {
                feed_str(&mut h, key);
                feed_str(&mut h, &value.to_string());
            }
        }
        if !self.launch_args.is_empty() {
            h.update(b"launch_args");
            feed_str_slice(&mut h, &self.launch_args);
        }

        h.finalize().iter().map(|b| format!("{b:02x}")).collect()
    }
}
