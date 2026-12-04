mod discovery;
mod slug;
mod user;
mod validate;

pub use discovery::{MANIFEST_FILE_NAME, discover};
pub use slug::{is_valid_name, slugify};
pub use user::{
    BrokerDecl, ToolsDecl, USER_CONFIG_FILE, UserConfig, load_user_config, parse_user_config,
    user_config_path,
};

use serde::Deserialize;
use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;

/// The declarative sandbox manifest (`devcroft.toml`), fully resolved:
/// every optional field carries its documented default and
/// `sandbox.name` is guaranteed present and valid.
#[derive(Debug, Clone, PartialEq)]
pub struct Manifest {
    pub sandbox: Sandbox,
    pub env: Env,
    pub filesystem: Filesystem,
    pub network: Network,
    pub ssh: Ssh,
    pub hooks: Hooks,
    pub provisioning: Provisioning,
    pub runtime: Runtime,
    pub identity: Identity,
}

/// `[identity]`: who the sandbox's processes are inside
/// (`add-sandbox-identity`). Which host ids they stand for is never the
/// repository's to say, so `mode` accepts only `shared`, the user's own.
#[derive(Debug, Clone, PartialEq)]
pub struct Identity {
    pub user: String,
}

/// `[identity]` as written.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct RawIdentity {
    user: Option<String>,
    mode: Option<String>,
}

/// `[runtime]`: which devcroft runtime generation the project requires
/// (`add-own-userland` D2). It changes no provider setting; `up` refuses a
/// binary whose generation differs (`crate::runtime::GENERATION`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Runtime {
    /// `None` when the project does not pin one; `up` then uses the
    /// binary's and prints the line that pins it.
    pub generation: Option<u32>,
}

/// `[runtime]` as written, before the positive-integer check.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct RawRuntime {
    generation: Option<i64>,
}

/// The policy a provider's activation script runs under
/// (`sandbox-provisioning` P2): its own context, separate from the runtime
/// one sessions get, and **inheriting nothing from it**. A hook that runs
/// `npm ci` needs a registry; the sandbox it prepares should not keep
/// reaching it. Only the network differs today: the filesystem is the
/// runtime one, and the home is already the sandbox's own.
#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default)]
pub struct Provisioning {
    pub network: ProvisioningNetwork,
}

/// `[provisioning.network]`: the hosts the activation script may reach,
/// through its own proxy. Empty is no network at all, not the runtime's.
#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default)]
pub struct ProvisioningNetwork {
    pub allow: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Sandbox {
    pub name: String,
}

/// The one isolation tier devcroft provides.
///
/// `remove-gvisor-backend` collapsed the axis: there was a `hardened`
/// tier backed by gVisor, and it was removed because Landlock cannot
/// mediate `mount()` — which `runsc` requires — so the two could not be
/// stacked at all, and because the tier sat in a squeezed middle between
/// a cheaper process tier and a stronger VM. `[sandbox].isolation` still
/// parses, so a manifest naming the removed tier gets a message that says
/// so rather than a generic unknown-value error (see
/// [`ConfigError::RemovedIsolationTier`]); it just has one valid value.
pub const ISOLATION_TIER: &str = "process";

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default)]
pub struct Env {
    pub provider: String,
    /// Literal values set in the sandbox, from the manifest.
    ///
    /// A manifest is committed, so these are configuration and never secrets —
    /// `forward` is the key for anything whose value lives on the host.
    pub vars: BTreeMap<String, String>,
    /// Names whose **values come from the host**, forwarded into the sandbox.
    ///
    /// The declared exception to `own-sandbox-environment`'s rule that the
    /// invoking shell does not reach the sandbox, and the simple answer to
    /// giving an agent a credential: it arrives because the project said so,
    /// in a file a reviewer reads, rather than because someone's shell
    /// happened to hold it.
    pub forward: Vec<String>,
    /// `swift` only: refuse `up` when nothing in the project needs Apple
    /// platforms, instead of warning. Off by default — an explicit
    /// `provider = "swift"` is honoured as written, and the evidence scan
    /// is advice. A project that wants the scan to be a gate says so here,
    /// in the committed file, rather than having an inference decide.
    pub require_native_apple_evidence: bool,
    /// `pixi` only: which workspace file and named environment to use
    /// (`add-pixi-provider` P1). Absent means the sole eligible root file
    /// and pixi's `default` environment, never an ambient selection.
    pub pixi: Option<PixiSelection>,
}

/// `[env.pixi]`. Both keys are optional; unknown keys are config errors.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PixiSelection {
    /// Relative path to `pixi.toml` or a `pyproject.toml` with `[tool.pixi]`.
    pub manifest: Option<String>,
    /// An exact named environment.
    pub environment: Option<String>,
}

impl Default for Env {
    fn default() -> Self {
        Env {
            provider: "flox".to_string(),
            vars: BTreeMap::new(),
            forward: Vec::new(),
            require_native_apple_evidence: false,
            pixi: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default)]
pub struct Filesystem {
    pub allow: Vec<String>,
    pub read: Vec<String>,
    pub deny: Vec<String>,
}

impl Default for Filesystem {
    fn default() -> Self {
        Filesystem {
            allow: vec![".".to_string()],
            read: Vec::new(),
            deny: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default)]
pub struct Network {
    pub default: NetworkDefault,
    pub allow: Vec<String>,
    /// Loopback TCP ports the sandbox may bind *and* connect on, granted
    /// independently of `default`/`allow` — those two govern **outbound**
    /// egress, this governs local listeners.
    ///
    /// Without this, `default = "deny"` denies `bind`/`listen` outright,
    /// including on loopback, so a dev server or a database inside the
    /// sandbox cannot come up at all; the only workaround was
    /// `default = "allow"`, which restores binding by dropping egress
    /// filtering entirely. That was documented as a gap in the policy
    /// model itself — it is not: nono's profile schema has always had the
    /// field, devcroft simply never emitted it (see
    /// `policy::NonoNetwork::open_port`).
    ///
    /// Loopback only, and explicit ports only. Confirmed live against
    /// nono 0.71.0 on Linux: a profile with `block: true` plus
    /// `open_port` binds `127.0.0.1:<port>` successfully, while the
    /// neighboring `listen_port` field grants neither a loopback nor a
    /// `0.0.0.0` bind on this platform — so this maps to `open_port`, and
    /// binding a non-loopback address stays denied.
    pub ports: Vec<u16>,
    /// Which loopback TCP ports the sandbox may bind and connect on
    /// (`allow-loopback-ephemeral-ports`). `"declared"`, the default, is
    /// `ports`, declared service ports and the proxy port. `"any"` adds every
    /// port, including one the kernel chooses (`bind :0`), and is valid only
    /// where the sandbox has a loopback of its own: refused here with
    /// `default = "allow"`, and at `up` wherever no network namespace exists.
    pub loopback: NetworkLoopback,
    /// Ports the provider's declared services bind, keyed by service name
    /// (`network.services.<name>`), and whether each is exposed on the host.
    ///
    /// devcroft's own declaration, because the provider's service schema
    /// (flox's `[services]`) has no port field and devcroft does not own it:
    /// a port lives in a command string or a `vars` entry, neither of which
    /// can be parsed reliably (`service-ports`, `add-port-allocation`). A
    /// declared port is granted like one in `ports`. A name the provider
    /// does not declare fails at start, rather than doing nothing.
    pub services: BTreeMap<String, ServicePort>,
}

/// One service's entry in `network.services`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ServicePort {
    /// The port the service binds, unchanged, inside a sandbox with its own
    /// network namespace. Optional when `var` is set: a sandbox without one
    /// gets an allocated port instead.
    #[serde(default)]
    pub port: Option<u16>,
    /// The variable that carries the service's port (`add-port-allocation`).
    /// Where sandboxes share the host's loopback, devcroft chooses a free
    /// port per sandbox and substitutes it for this variable in the
    /// service's generated config; the service must read its port from it.
    /// Where a sandbox has its own namespace, nothing is allocated.
    #[serde(default)]
    pub var: Option<String>,
    /// Reach it from the host through an allocated port. Fleet agents
    /// only, for now.
    #[serde(default)]
    pub expose: bool,
}

impl Default for Network {
    fn default() -> Self {
        Network {
            default: NetworkDefault::Deny,
            allow: Vec::new(),
            ports: Vec::new(),
            loopback: NetworkLoopback::Declared,
            services: BTreeMap::new(),
        }
    }
}

/// `network.loopback`; see [`Network::loopback`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum NetworkLoopback {
    #[default]
    Declared,
    Any,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NetworkDefault {
    Deny,
    Allow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(default)]
pub struct Ssh {
    pub forward_agent: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Default)]
#[serde(default)]
pub struct Hooks {
    pub post_create: Option<String>,
    pub post_start: Option<String>,
}

/// Deserialization target used before mandatory-field checks run;
/// `sandbox.name` is optional here so a missing name produces
/// [`ConfigError::MissingName`] instead of a generic serde error.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
struct RawManifest {
    sandbox: RawSandbox,
    env: Env,
    filesystem: Filesystem,
    network: Network,
    ssh: Ssh,
    hooks: Hooks,
    provisioning: Provisioning,
    runtime: RawRuntime,
    identity: RawIdentity,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
struct RawSandbox {
    name: Option<String>,
    /// Raw, so a removed or unknown tier produces devcroft's own message
    /// rather than serde's "unknown variant".
    isolation: Option<String>,
}

#[derive(Debug)]
pub enum ConfigError {
    NotFound,
    Io(std::io::Error),
    Parse(String),
    UnknownKey {
        path: String,
        suggestion: Option<String>,
    },
    MissingName,
    /// A name appears in both `[env.vars]` and `[env] forward` — one sets a
    /// literal, the other takes the host's value, and which wins is not
    /// something a reader should have to guess.
    EnvVarBothSetAndForwarded {
        name: String,
    },
    /// A key that only one provider acts on, set under another — it would
    /// be silently inert, which a committed manifest must not be.
    KeyRequiresProvider {
        key: &'static str,
        provider: &'static str,
        actual: String,
    },
    /// A grant of one host copy of a base name (`/usr/bin/grep`) in a
    /// sandbox whose provider is not native (`add-own-userland` 3.5): it
    /// would put the host's userland back one file at a time, under the
    /// project's name instead of a declared native mode.
    HostToolGrant {
        field: &'static str,
        path: String,
        name: String,
    },
    InvalidName {
        name: String,
        suggestion: String,
    },
    InvalidPath {
        field: &'static str,
        value: String,
    },
    UselessDeny {
        path: String,
    },
    /// A value outside what its key accepts, with the reason.
    InvalidValue {
        key: &'static str,
        value: String,
        reason: &'static str,
    },
    InvalidProvider(crate::provider::ProviderError),
    /// `[sandbox].isolation` names the tier `remove-gvisor-backend`
    /// removed. Its own variant rather than a generic invalid-value
    /// error, because the spec requires the message to name the removed
    /// tier, the supported one, and the path to a stronger boundary.
    RemovedIsolationTier {
        name: String,
    },
    /// `[sandbox].isolation` names something that never existed.
    InvalidIsolationTier {
        name: String,
    },
    /// A `[tools]` section in `devcroft.toml`. Its own variant rather than a
    /// bare unknown key, because the reader is likely to have meant it: the
    /// tooling layer is the user's, never the project's
    /// (`add-agent-workload` design.md Decision 1), and the message says
    /// where it goes instead.
    ToolsInManifest,
    /// An error in the user configuration file, which is named, since it is
    /// not the file a reader of the project would look in.
    InUserConfig {
        file: String,
        error: Box<ConfigError>,
    },
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigError::NotFound => write!(
                f,
                "no {MANIFEST_FILE_NAME} found in this directory or its ancestors; run `devcroft init`"
            ),
            ConfigError::Io(e) => write!(f, "reading manifest: {e}"),
            ConfigError::EnvVarBothSetAndForwarded { name } => write!(
                f,
                "`{name}` is both set in [env.vars] and listed in [env] forward; \
                 one gives it a literal value and the other takes the host's — \
                 remove it from whichever you did not mean"
            ),
            ConfigError::KeyRequiresProvider {
                key,
                provider,
                actual,
            } => write!(
                f,
                "`{key}` only applies to `provider = \"{provider}\"`; this manifest declares \
                 `{actual}`, under which the key would do nothing"
            ),
            ConfigError::HostToolGrant { field, path, name } => write!(
                f,
                "`filesystem.{field}` grants `{path}`, the host's own `{name}`; a sandbox \
                 gets `{name}` from its environment or from devcroft's runtime, never from \
                 the host one file at a time. Add `{name}` to the environment to pin your \
                 own; only a provider that declares native mode runs on the host's userland, \
                 and no provider in a standard build does (docs/base-runtime.md)"
            ),
            ConfigError::Parse(e) => write!(f, "invalid TOML: {e}"),
            ConfigError::UnknownKey { path, suggestion } => {
                write!(f, "unknown key `{path}`")?;
                if let Some(s) = suggestion {
                    write!(f, "; did you mean `{s}`?")?;
                }
                Ok(())
            }
            ConfigError::MissingName => write!(f, "`[sandbox].name` is required"),
            ConfigError::InvalidName { name, suggestion } => write!(
                f,
                "invalid sandbox name `{name}`: must match [a-z0-9][a-z0-9-]{{0,31}}; try `{suggestion}`"
            ),
            ConfigError::InvalidPath { field, value } => {
                write!(f, "invalid path in `filesystem.{field}`: `{value}`")
            }
            ConfigError::InvalidValue { key, value, reason } => {
                write!(f, "invalid `{key}` = `{value}`: {reason}")
            }
            ConfigError::UselessDeny { path } => write!(
                f,
                "`filesystem.deny` entry `{path}` is never granted by `allow` or `read`"
            ),
            ConfigError::InvalidProvider(e) => write!(f, "{e}"),
            ConfigError::RemovedIsolationTier { name } => write!(
                f,
                "`[sandbox].isolation = \"{name}\"` names a tier devcroft no longer \
                 provides; the supported tier is `{ISOLATION_TIER}`. For a boundary \
                 stronger than the process tier, run devcroft inside a VM — that is \
                 the supported path, and is already how the macOS path works"
            ),
            ConfigError::InvalidIsolationTier { name } => write!(
                f,
                "`[sandbox].isolation = \"{name}\"` is not a known isolation tier; \
                 the supported tier is `{ISOLATION_TIER}`"
            ),
            ConfigError::ToolsInManifest => write!(
                f,
                "`[tools]` does not belong in {MANIFEST_FILE_NAME}: a tooling layer is the \
                 user's, not the project's; put it in ~/.config/{USER_CONFIG_FILE} \
                 (`$XDG_CONFIG_HOME/{USER_CONFIG_FILE}`), or pass `devcroft up --tools <dir>`"
            ),
            ConfigError::InUserConfig { file, error } => write!(f, "{file}: {error}"),
        }
    }
}

impl std::error::Error for ConfigError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Warning {
    /// `filesystem.allow`/`read` grants a known credential directory.
    SensitivePath { field: &'static str, path: String },
    /// An `[env] vars` value looks like it expects host interpolation,
    /// which devcroft never performs.
    NoInterpolation,
}

impl fmt::Display for Warning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Warning::SensitivePath { field, path } => write!(
                f,
                "`filesystem.{field}` grants `{path}`, a known credential directory"
            ),
            Warning::NoInterpolation => write!(
                f,
                "`[env] vars` values are literal strings; host environment variables are not interpolated"
            ),
        }
    }
}

/// Discover and load the manifest starting from `start` and its ancestors.
pub fn load(start: &Path) -> Result<(Manifest, Vec<Warning>), ConfigError> {
    let manifest_path = discover(start).map_err(|_| ConfigError::NotFound)?;
    let text = std::fs::read_to_string(&manifest_path).map_err(ConfigError::Io)?;
    parse(&text)
}

/// Parse and validate manifest text directly (used by tests and `init`'s
/// preview/dry-run path).
/// `[A-Za-z_][A-Za-z0-9_]*`: a name a shell can expand, which is what an
/// allocated port's variable has to be for a service command to read it.
fn is_env_var_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

pub fn parse(text: &str) -> Result<(Manifest, Vec<Warning>), ConfigError> {
    let table = text
        .parse::<toml::Table>()
        .map_err(|e| ConfigError::Parse(e.to_string()))?;
    if table.contains_key("tools") {
        return Err(ConfigError::ToolsInManifest);
    }
    validate::check_unknown_keys(&table)?;

    let raw: RawManifest = toml::Value::Table(table)
        .try_into()
        .map_err(|e| ConfigError::Parse(e.to_string()))?;

    let name = raw.sandbox.name.ok_or(ConfigError::MissingName)?;
    if !is_valid_name(&name) {
        return Err(ConfigError::InvalidName {
            suggestion: slugify(&name),
            name,
        });
    }

    crate::provider::validate_provider(&raw.env.provider).map_err(ConfigError::InvalidProvider)?;
    // A sandbox with `default = "allow"` shares the host's loopback (no
    // network namespace is made for it), so "any port on its loopback"
    // would be any port on the host's: a wider grant than the one written.
    if raw.network.loopback == NetworkLoopback::Any && raw.network.default == NetworkDefault::Allow
    {
        return Err(ConfigError::Parse(
            "network.loopback = \"any\" cannot be combined with network.default = \"allow\": \
             an allow-default sandbox shares the host's loopback, so \"any\" would grant \
             every port on the host's loopback rather than on the sandbox's own"
                .to_string(),
        ));
    }
    for (name, service) in &raw.network.services {
        if service.port == Some(0) {
            return Err(ConfigError::Parse(format!(
                "network.services.{name}.port: 0 is not a port a service can bind (1-65535)"
            )));
        }
        if service.port.is_none() && service.var.is_none() {
            return Err(ConfigError::Parse(format!(
                "network.services.{name}: give the service's `port`, a `var` that carries \
                 an allocated one, or both"
            )));
        }
        if service.expose && service.port.is_none() {
            return Err(ConfigError::Parse(format!(
                "network.services.{name}.expose: a host mapping needs the `port` the \
                 service binds inside its sandbox"
            )));
        }
        if let Some(var) = &service.var
            && !is_env_var_name(var)
        {
            return Err(ConfigError::Parse(format!(
                "network.services.{name}.var: {var:?} is not an environment variable name \
                 (letters, digits and `_`, not starting with a digit)"
            )));
        }
    }
    // A manifest that omits the key is fine and gets no output at all —
    // the spec's "Manifest omits the isolation level" scenario rules out
    // a deprecation notice for the common case.
    match raw.sandbox.isolation.as_deref() {
        None => {}
        Some(t) if t == ISOLATION_TIER => {}
        Some("hardened") => {
            return Err(ConfigError::RemovedIsolationTier {
                name: "hardened".to_string(),
            });
        }
        Some(other) => {
            return Err(ConfigError::InvalidIsolationTier {
                name: other.to_string(),
            });
        }
    }

    let generation = match raw.runtime.generation {
        None => None,
        Some(g) if g >= 1 && g <= i64::from(u32::MAX) => Some(g as u32),
        Some(g) => {
            return Err(ConfigError::Parse(format!(
                "runtime.generation: {g} is not a runtime generation (a positive integer; \
                 this devcroft's is {})",
                crate::runtime::GENERATION
            )));
        }
    };

    let user = raw
        .identity
        .user
        .unwrap_or_else(|| crate::identity::DEFAULT_USER.to_owned());
    if !crate::identity::valid_user(&user) {
        return Err(ConfigError::Parse(format!(
            "identity.user: {user:?} is not a name a sandbox's user can have (lowercase \
             letters, digits, `_` and `-`, not starting with a digit or `-`, at most 32; \
             not `root` or `nobody`)"
        )));
    }
    match raw.identity.mode.as_deref() {
        None | Some("shared") => {}
        Some("separate") => {
            return Err(ConfigError::Parse(
                "identity.mode: `separate` is the user's choice, never a manifest's: it can \
                 leave files in the project that the user cannot edit; and this devcroft does \
                 not implement it yet"
                    .to_owned(),
            ));
        }
        Some(other) => {
            return Err(ConfigError::Parse(format!(
                "identity.mode: {other:?} is not a mode; a manifest may say only `shared`"
            )));
        }
    }

    validate::check_filesystem(&raw.filesystem)?;
    validate::check_env(&raw.env)?;
    validate::check_host_tool_grants(&raw.filesystem, &raw.env.provider)?;

    let mut warnings = Vec::new();
    validate::collect_warnings(&raw.env, &raw.filesystem, &mut warnings);

    // `flake`/`flakes` are accepted aliases for `nix` (validated above);
    // normalized here so exactly one canonical name ever reaches provider
    // dispatch, `status` output, and policy rule origins.
    let mut env = raw.env;
    env.provider = crate::provider::normalize_provider_name(&env.provider);

    Ok((
        Manifest {
            sandbox: Sandbox { name },
            env,
            filesystem: raw.filesystem,
            network: raw.network,
            ssh: raw.ssh,
            hooks: raw.hooks,
            provisioning: raw.provisioning,
            runtime: Runtime { generation },
            identity: Identity { user },
        },
        warnings,
    ))
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_host_copy_of_a_base_name_is_refused_unless_the_provider_is_native() {
        let manifest = |provider: &str, field: &str, path: &str| {
            format!(
                "[sandbox]\nname = \"p\"\n[env]\nprovider = \"{provider}\"\n\
                 [filesystem]\n{field} = [\".\", \"{path}\"]\n"
            )
        };
        for (field, path, name) in [
            ("read", "/usr/bin/grep", "grep"),
            ("read", "/bin/sh", "sh"),
            ("allow", "/opt/homebrew/bin/sed", "sed"),
            ("read", "/usr/bin/env/", "env"),
        ] {
            let err = parse(&manifest("flox", field, path)).unwrap_err();
            assert!(
                matches!(&err, ConfigError::HostToolGrant { name: n, .. } if n == name),
                "{path}: {err}"
            );
            assert!(err.to_string().contains("native mode"), "{err}");
        }
        // Not a base name, not a host bin directory, or a native provider.
        for (provider, path) in [
            ("flox", "/usr/bin/python3"),
            ("flox", "/opt/tools/grep"),
            #[cfg(feature = "research-swift-provider")]
            ("swift", "/usr/bin/grep"),
        ] {
            parse(&manifest(provider, "read", path))
                .unwrap_or_else(|e| panic!("{provider} {path}: {e}"));
        }
    }

    #[test]
    fn identity_parses_and_is_strictly_checked() {
        let base = "[sandbox]\nname = \"p\"\n";
        assert_eq!(parse(base).unwrap().0.identity.user, "devcroft");
        let parsed = parse(&format!(
            "{base}[identity]\nuser = \"dev\"\nmode = \"shared\"\n"
        ));
        assert_eq!(parsed.unwrap().0.identity.user, "dev");
        for (line, key) in [
            ("user = \"root\"", "identity.user"),
            ("user = \"a:b\"", "identity.user"),
            ("mode = \"separate\"", "identity.mode"),
            ("mode = \"x\"", "identity.mode"),
            ("uid = 501", "identity.uid"),
        ] {
            let err = parse(&format!("{base}[identity]\n{line}\n")).unwrap_err();
            assert!(err.to_string().contains(key), "{line}: {err}");
        }
    }

    #[test]
    fn runtime_generation_parses_and_is_strictly_checked() {
        let base = "[sandbox]\nname = \"p\"\n";
        let (m, _) = parse(&format!("{base}[runtime]\ngeneration = 1\n")).unwrap();
        assert_eq!(m.runtime.generation, Some(1));
        let (m, _) = parse(base).unwrap();
        assert_eq!(m.runtime.generation, None);
        let err = parse(&format!("{base}[runtime]\nshell = \"bash\"\n")).unwrap_err();
        assert!(err.to_string().contains("runtime.shell"), "{err}");
        for bad in ["0", "-1", "\"1\""] {
            assert!(
                parse(&format!("{base}[runtime]\ngeneration = {bad}\n")).is_err(),
                "generation = {bad} must be refused"
            );
        }
    }

    #[test]
    fn provisioning_network_parses_and_inherits_nothing_from_runtime() {
        let (m, _) = parse(
            "[sandbox]\nname = \"p\"\n\n[network]\nallow = [\"api.example.com\"]\n\n\
             [provisioning.network]\nallow = [\"registry.npmjs.org\"]\n",
        )
        .unwrap();
        assert_eq!(m.provisioning.network.allow, ["registry.npmjs.org"]);
        // Absent, it is empty: not the runtime's allowlist.
        let (m, _) =
            parse("[sandbox]\nname = \"p\"\n\n[network]\nallow = [\"a.example\"]\n").unwrap();
        assert!(m.provisioning.network.allow.is_empty());
        // Unknown keys are named by their full path.
        let err =
            parse("[sandbox]\nname = \"p\"\n\n[provisioning.network]\nalow = []\n").unwrap_err();
        assert!(
            err.to_string().contains("provisioning.network.alow"),
            "{err}"
        );
    }

    #[test]
    fn network_services_parse_and_are_strictly_checked() {
        let base = "[sandbox]\nname = \"p\"\n";
        let (m, _) = parse(&format!(
            "{base}[network.services.api]\nport = 8710\nexpose = true\n\
             [network.services.db]\nport = 5432\n"
        ))
        .unwrap();
        assert_eq!(
            m.network.services["api"],
            ServicePort {
                port: Some(8710),
                var: None,
                expose: true
            }
        );
        assert_eq!(
            m.network.services["db"],
            ServicePort {
                port: Some(5432),
                var: None,
                expose: false
            }
        );
        // Absent: nothing, as before the key existed.
        assert!(parse(base).unwrap().0.network.services.is_empty());

        // An unknown field is named with its full path.
        let err = parse(&format!(
            "{base}[network.services.api]\nport = 1\nexpsoe = true\n"
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains("network.services.api.expsoe"), "{err}");
        // A port is required, and must be one a service can bind.
        assert!(parse(&format!("{base}[network.services.api]\nexpose = true\n")).is_err());
        let err = parse(&format!("{base}[network.services.api]\nport = 0\n"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("network.services.api.port"), "{err}");
    }

    use super::*;

    /// One name cannot both be given a literal and take the host's value.
    /// Refused rather than resolved by precedence: which wins is not something
    /// a reader of a committed manifest should have to guess, and the two mean
    /// opposite things about where a value comes from.
    #[test]
    fn a_name_cannot_be_both_set_and_forwarded() {
        let err = parse(
            r#"
            [sandbox]
            name = "myproj"
            [env]
            forward = ["TOKEN"]
            [env.vars]
            TOKEN = "literal"
            "#,
        )
        .unwrap_err();
        match err {
            ConfigError::EnvVarBothSetAndForwarded { name } => assert_eq!(name, "TOKEN"),
            other => panic!("expected EnvVarBothSetAndForwarded, got {other:?}"),
        }
    }

    /// The control: the two keys are fine side by side on different names.
    #[test]
    fn set_and_forwarded_names_coexist_when_distinct() {
        let (m, _) = parse(
            r#"
            [sandbox]
            name = "myproj"
            [env]
            forward = ["ANTHROPIC_API_KEY"]
            [env.vars]
            RUST_LOG = "debug"
            "#,
        )
        .unwrap();
        assert_eq!(m.env.forward, vec!["ANTHROPIC_API_KEY".to_string()]);
        assert_eq!(
            m.env.vars.get("RUST_LOG").map(String::as_str),
            Some("debug")
        );
    }

    #[test]
    fn minimal_manifest_gets_defaults() {
        let (m, warnings) = parse("[sandbox]\nname = \"myproj\"\n").unwrap();
        assert_eq!(m.sandbox.name, "myproj");
        assert_eq!(m.env.provider, "flox");
        assert_eq!(m.filesystem.allow, vec!["."]);
        assert_eq!(m.network.default, NetworkDefault::Deny);
        assert!(m.hooks.post_create.is_none());
        assert!(warnings.is_empty());
    }

    #[test]
    fn missing_name_is_an_error() {
        let err = parse("").unwrap_err();
        assert!(matches!(err, ConfigError::MissingName));
    }

    #[test]
    fn unknown_top_level_key_suggests_section() {
        let err = parse(
            r#"
            [sandbox]
            name = "myproj"
            [netwrk]
            default = "deny"
            "#,
        )
        .unwrap_err();
        match err {
            ConfigError::UnknownKey { path, suggestion } => {
                assert_eq!(path, "netwrk");
                assert_eq!(suggestion.as_deref(), Some("network"));
            }
            other => panic!("expected UnknownKey, got {other:?}"),
        }
    }

    #[test]
    fn unknown_nested_key_reports_full_path() {
        let err = parse(
            r#"
            [sandbox]
            name = "myproj"
            nmae = "typo"
            "#,
        )
        .unwrap_err();
        match err {
            ConfigError::UnknownKey { path, suggestion } => {
                assert_eq!(path, "sandbox.nmae");
                assert_eq!(suggestion.as_deref(), Some("name"));
            }
            other => panic!("expected UnknownKey, got {other:?}"),
        }
    }

    #[test]
    fn env_vars_keys_are_not_schema_checked() {
        let (m, _) = parse(
            r#"
            [sandbox]
            name = "myproj"
            [env.vars]
            ANYTHING_GOES = "1"
            "#,
        )
        .unwrap();
        assert_eq!(
            m.env.vars.get("ANYTHING_GOES").map(String::as_str),
            Some("1")
        );
    }

    #[test]
    fn invalid_name_reports_slug_suggestion() {
        let err = parse("[sandbox]\nname = \"My Project\"\n").unwrap_err();
        match err {
            ConfigError::InvalidName { name, suggestion } => {
                assert_eq!(name, "My Project");
                assert_eq!(suggestion, "my-project");
            }
            other => panic!("expected InvalidName, got {other:?}"),
        }
    }

    #[test]
    fn deny_within_allow_succeeds() {
        let (m, _) = parse(
            r#"
            [sandbox]
            name = "myproj"
            [filesystem]
            allow = ["~"]
            deny = ["~/.ssh"]
            "#,
        )
        .unwrap();
        assert_eq!(m.filesystem.deny, vec!["~/.ssh"]);
    }

    #[test]
    fn deny_outside_any_grant_is_useless() {
        let err = parse(
            r#"
            [sandbox]
            name = "myproj"
            [filesystem]
            allow = ["src"]
            deny = ["docs"]
            "#,
        )
        .unwrap_err();
        assert!(matches!(err, ConfigError::UselessDeny { path } if path == "docs"));
    }

    #[test]
    fn traversal_in_allow_is_rejected() {
        let err = parse(
            r#"
            [sandbox]
            name = "myproj"
            [filesystem]
            allow = ["../../etc"]
            "#,
        )
        .unwrap_err();
        assert!(
            matches!(err, ConfigError::InvalidPath { field, value } if field == "allow" && value == "../../etc")
        );
    }

    #[test]
    fn traversal_in_read_is_rejected() {
        let err = parse(
            r#"
            [sandbox]
            name = "myproj"
            [filesystem]
            read = ["src/../../secrets"]
            "#,
        )
        .unwrap_err();
        assert!(matches!(err, ConfigError::InvalidPath { field, .. } if field == "read"));
    }

    #[test]
    fn traversal_under_home_or_absolute_is_also_rejected() {
        // `..` breaks is_within's containment model (deny-wins-over-allow,
        // sensitive-path warnings, baseline-deny-unless-granted) regardless
        // of which root it's rooted under, not just the project root.
        for value in ["~/../../etc", "/etc/../root"] {
            let err = parse(&format!(
                "[sandbox]\nname = \"myproj\"\n[filesystem]\nallow = [{value:?}]\n"
            ))
            .unwrap_err();
            assert!(
                matches!(err, ConfigError::InvalidPath { .. }),
                "expected {value:?} to be rejected, got {err:?}"
            );
        }
    }

    #[test]
    fn a_literal_dotdot_looking_prefix_is_not_a_traversal() {
        // Component-based, not substring-based: a directory that merely
        // starts with ".." (e.g. "..bak") is a real, unambiguous name and
        // must not be rejected.
        let (manifest, _) = parse(
            r#"
            [sandbox]
            name = "myproj"
            [filesystem]
            allow = ["..bak"]
            "#,
        )
        .unwrap();
        assert_eq!(manifest.filesystem.allow, vec!["..bak".to_string()]);
    }

    #[test]
    fn sensitive_allow_warns_but_succeeds() {
        let (_, warnings) = parse(
            r#"
            [sandbox]
            name = "myproj"
            [filesystem]
            allow = ["~/.ssh"]
            "#,
        )
        .unwrap();
        assert!(warnings.contains(&Warning::SensitivePath {
            field: "allow",
            path: "~/.ssh".to_string(),
        }));
    }

    #[test]
    fn interpolation_looking_value_warns() {
        let (m, warnings) = parse(
            r#"
            [sandbox]
            name = "myproj"
            [env.vars]
            TOKEN = "$HOST_TOKEN"
            "#,
        )
        .unwrap();
        assert_eq!(
            m.env.vars.get("TOKEN").map(String::as_str),
            Some("$HOST_TOKEN")
        );
        assert!(warnings.contains(&Warning::NoInterpolation));
    }

    #[test]
    fn provider_override_leaves_default() {
        let (m, _) = parse(
            r#"
            [sandbox]
            name = "myproj"
            [network]
            default = "allow"
            allow = ["github.com"]
            "#,
        )
        .unwrap();
        assert_eq!(m.network.default, NetworkDefault::Allow);
        assert_eq!(m.network.allow, vec!["github.com"]);
    }

    #[test]
    fn network_loopback_defaults_to_declared_and_parses_any() {
        let (m, _) = parse("[sandbox]\nname = \"m\"\n").unwrap();
        assert_eq!(m.network.loopback, NetworkLoopback::Declared);
        let (m, _) = parse("[sandbox]\nname = \"m\"\n[network]\nloopback = \"any\"\n").unwrap();
        assert_eq!(m.network.loopback, NetworkLoopback::Any);
        let (m, _) =
            parse("[sandbox]\nname = \"m\"\n[network]\nloopback = \"declared\"\n").unwrap();
        assert_eq!(m.network.loopback, NetworkLoopback::Declared);
        assert!(parse("[sandbox]\nname = \"m\"\n[network]\nloopback = \"all\"\n").is_err());
    }

    /// Spec: "Allow-default network".
    #[test]
    fn loopback_any_with_allow_default_is_refused_naming_both_keys() {
        let err =
            parse("[sandbox]\nname = \"m\"\n[network]\ndefault = \"allow\"\nloopback = \"any\"\n")
                .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("network.loopback") && msg.contains("network.default"),
            "{msg}"
        );
        assert!(msg.contains("host's loopback"), "{msg}");
    }

    #[test]
    fn network_ports_parse_and_default_to_empty() {
        let (bare, _) = parse("[sandbox]\nname = \"myproj\"\n").unwrap();
        assert!(
            bare.network.ports.is_empty(),
            "omitting the key must grant no ports"
        );

        let (m, warnings) = parse(
            r#"
            [sandbox]
            name = "myproj"
            [network]
            default = "deny"
            ports = [5432, 6379]
            "#,
        )
        .unwrap();
        // The combination that matters: egress denied *and* local ports
        // granted. These are independent axes, not a contradiction — the
        // whole point of the key.
        assert_eq!(m.network.default, NetworkDefault::Deny);
        assert_eq!(m.network.ports, vec![5432, 6379]);
        assert!(warnings.is_empty());
    }

    #[test]
    fn out_of_range_port_is_a_config_error() {
        // 65536 does not fit u16; this must fail as a config error rather
        // than wrapping to 0 (which nono would read as "any port").
        assert!(parse("[sandbox]\nname = \"m\"\n[network]\nports = [65536]\n").is_err());
    }

    #[test]
    fn host_provider_is_rejected_as_config_error() {
        let err = parse("[sandbox]\nname = \"myproj\"\n[env]\nprovider = \"host\"\n").unwrap_err();
        match err {
            ConfigError::InvalidProvider(crate::provider::ProviderError::OutOfScope {
                name,
                ..
            }) => assert_eq!(name, "host"),
            other => panic!("expected InvalidProvider(OutOfScope), got {other:?}"),
        }
    }

    /// `add-pixi-provider` P1: `[env.pixi]` is a closed table that only
    /// `provider = "pixi"` acts on, with a relative manifest path and a
    /// plain environment name.
    #[test]
    fn env_pixi_selection_is_validated() {
        let base = "[sandbox]\nname = \"p\"\n[env]\nprovider = \"pixi\"\n";
        let (m, _) = parse(&format!(
            "{base}[env.pixi]\nmanifest = \"sub/pixi.toml\"\nenvironment = \"dev\"\n"
        ))
        .unwrap();
        let pixi = m.env.pixi.unwrap();
        assert_eq!(pixi.manifest.as_deref(), Some("sub/pixi.toml"));
        assert_eq!(pixi.environment.as_deref(), Some("dev"));
        assert!(parse(base).unwrap().0.env.pixi.is_none());
        for (extra, needle) in [
            ("[env.pixi]\nenviroment = \"dev\"\n", "env.pixi.enviroment"),
            (
                "[env.pixi]\nmanifest = \"../pixi.toml\"\n",
                "env.pixi.manifest",
            ),
            (
                "[env.pixi]\nmanifest = \"/abs/pixi.toml\"\n",
                "env.pixi.manifest",
            ),
            (
                "[env.pixi]\nenvironment = \"a b\"\n",
                "env.pixi.environment",
            ),
        ] {
            let err = parse(&format!("{base}{extra}")).unwrap_err().to_string();
            assert!(err.contains(needle), "{extra}: {err}");
        }
        let err =
            parse("[sandbox]\nname = \"p\"\n[env]\nprovider = \"flox\"\n[env.pixi]\n").unwrap_err();
        assert!(
            matches!(
                err,
                ConfigError::KeyRequiresProvider {
                    key: "env.pixi",
                    ..
                }
            ),
            "{err}"
        );
    }

    #[test]
    fn hermit_provider_is_rejected_as_not_yet_supported() {
        let err =
            parse("[sandbox]\nname = \"myproj\"\n[env]\nprovider = \"hermit\"\n").unwrap_err();
        assert!(matches!(
            err,
            ConfigError::InvalidProvider(crate::provider::ProviderError::NotYetSupported { .. })
        ));
    }

    /// `add-test-runtime-fixture` introduces an internal seam that lets
    /// tests drive `up` with a provider of their own. This asserts the half
    /// of that which must stay *impossible*: the seam is an internal API,
    /// not a schema extension, so no fixture name may become selectable
    /// from a manifest (`provider-injection-seam`: "not reachable from a
    /// manifest or the published binary").
    ///
    /// Worth a test rather than a comment because the pressure to relax it
    /// is real and arrives later — once a fixture exists, making it
    /// nameable is a one-line change that would silently reintroduce the
    /// passthrough provider devcroft does not have.
    #[test]
    fn a_fixture_name_is_not_selectable_from_a_manifest() {
        for name in ["test", "fixture", "testprov"] {
            let err = parse(&format!(
                "[sandbox]\nname = \"myproj\"\n[env]\nprovider = {name:?}\n"
            ))
            .unwrap_err();
            assert!(
                matches!(err, ConfigError::InvalidProvider(_)),
                "provider {name:?} must be rejected by the parser, got {err:?}"
            );
        }
    }

    /// A project cannot declare a tooling layer (`add-agent-workload`
    /// design.md Decision 1, the decision that was reversed), and the
    /// refusal says where one goes instead.
    #[test]
    fn a_tools_section_in_the_manifest_is_refused_and_redirected() {
        let err =
            parse("[sandbox]\nname = \"myproj\"\n[tools]\npath = \"/opt/agents\"\n").unwrap_err();
        assert!(matches!(err, ConfigError::ToolsInManifest), "{err:?}");
        let msg = err.to_string();
        assert!(
            msg.contains(USER_CONFIG_FILE) && msg.contains("--tools"),
            "{msg}"
        );
    }

    /// Nor a credential request: it follows the layer to the user's
    /// configuration, and the manifest's schema gains no such key.
    #[test]
    fn the_manifest_gains_no_credential_key() {
        let err =
            parse("[sandbox]\nname = \"myproj\"\n[credentials]\nfile = \"/x\"\n").unwrap_err();
        assert!(matches!(err, ConfigError::UnknownKey { .. }), "{err:?}");
    }

    #[test]
    fn nix_provider_is_accepted() {
        let (m, _) = parse("[sandbox]\nname = \"myproj\"\n[env]\nprovider = \"nix\"\n").unwrap();
        assert_eq!(m.env.provider, "nix");
    }

    /// Spec: "Manifest omits the isolation level" — the supported tier is
    /// used, and **no deprecation output is produced**. A manifest that
    /// never mentioned the removed tier should not learn it existed.
    #[test]
    fn omitting_isolation_parses_with_no_warning() {
        let (_, warnings) = parse("[sandbox]\nname = \"myproj\"\n").unwrap();
        assert!(
            warnings.is_empty(),
            "omitting the key must produce no output at all, got {warnings:?}"
        );
    }

    #[test]
    fn the_supported_tier_parses() {
        assert!(
            parse(&format!(
                "[sandbox]\nname = \"myproj\"\nisolation = \"{ISOLATION_TIER}\"\n"
            ))
            .is_ok()
        );
    }

    /// Spec: "Manifest selects a removed tier" — the message names the
    /// removed tier, the supported tier, and the VM path, and there is no
    /// silent fallback. Asserted on the rendered text because the whole
    /// point of the dedicated variant is what the user reads.
    #[test]
    fn the_removed_hardened_tier_is_named_not_merely_rejected() {
        let err = parse("[sandbox]\nname = \"myproj\"\nisolation = \"hardened\"\n").unwrap_err();
        assert!(matches!(err, ConfigError::RemovedIsolationTier { .. }));
        let msg = err.to_string();
        assert!(
            msg.contains("hardened"),
            "must name the removed tier: {msg}"
        );
        assert!(
            msg.contains(ISOLATION_TIER),
            "must name the supported tier: {msg}"
        );
        assert!(
            msg.contains("VM"),
            "must name the stronger-boundary path: {msg}"
        );
    }

    /// A tier that never existed is distinguishable from the one that was
    /// removed — telling a typo it was "removed" would be a small lie.
    #[test]
    fn an_unknown_tier_is_not_reported_as_removed() {
        let err = parse("[sandbox]\nname = \"myproj\"\nisolation = \"vm\"\n").unwrap_err();
        assert!(matches!(err, ConfigError::InvalidIsolationTier { .. }));
    }

    #[test]
    fn nix_aliases_normalize_to_canonical_name() {
        for alias in ["flake", "flakes"] {
            let (m, _) = parse(&format!(
                "[sandbox]\nname = \"myproj\"\n[env]\nprovider = \"{alias}\"\n"
            ))
            .unwrap();
            assert_eq!(m.env.provider, "nix", "alias `{alias}` should normalize");
        }
    }
}
