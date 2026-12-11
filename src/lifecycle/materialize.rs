//! Confined materialization (`add-confined-materialization` C1): an
//! artifact provider's installer runs in a process of its own, `__materialize`,
//! which applies the materialization policy to itself before it starts the
//! installer, and reaches the network only through a proxy started for it.
//!
//! Built like provisioning (`up::run_provisioning`), with its own authority:
//! the installer writes the object being built and nothing else, while the
//! activation script later runs against the finished object and writes
//! nothing to the store. So the policy is never the provisioning one
//! ([`crate::policy::CompiledPolicy::for_materialization`]).
//!
//! The order is the provisioning process's, for the same reasons: the relay
//! listener is bound before restriction (listener-before-restriction), `HOME`
//! is the host's while the plan's `~/…` denials resolve, and the installer
//! gets exactly the environment it was handed, never this process's.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};

use serde::{Deserialize, Serialize};

use crate::policy::CompiledPolicy;

use super::up::{Confinement, confine_on_exec};

/// The hidden subcommand the materialization process runs as.
pub const ENTRY: &str = "__materialize";

/// The variable that hands the process its [`Installer`], as JSON.
pub const REQUEST_ENV: &str = "DEVCROFT_MATERIALIZE";

/// What the materialization process runs once it is restricted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Installer {
    pub program: PathBuf,
    pub args: Vec<String>,
    /// The installer's whole environment. Nothing of the materialization
    /// process's own reaches it.
    pub env: BTreeMap<String, String>,
    /// A file for the installer's standard output, instead of the log:
    /// created inside the boundary, so it must be somewhere the policy lets
    /// the installer write.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdout: Option<PathBuf>,
}

/// One confined installation, as the provider decided it.
pub(crate) struct Request<'a> {
    /// devcroft's own binary, which runs [`ENTRY`].
    pub exe: &'a Path,
    /// [`CompiledPolicy::for_materialization`]'s answer. The proxy's port is
    /// folded in here, once the proxy runs.
    pub policy: CompiledPolicy,
    /// `env` is the provider's allowlist; [`run`] adds the proxy and
    /// `TMPDIR`, and refuses anything that names a credential.
    pub installer: Installer,
    /// The object being built: the installer's working directory.
    pub staging: &'a Path,
    /// Its scoped temporary directory, granted by the policy.
    pub temp: &'a Path,
    /// Where the installer's output goes, appended.
    pub log: &'a Path,
    /// The materialization proxy's audit log.
    pub egress_log: &'a Path,
    /// The proxy's Unix socket. Its directory must be private to the caller.
    pub proxy_socket: &'a Path,
    /// Scratch for the Linux mount view.
    pub mount_root: &'a Path,
    /// The `[[credentials.broker]]` entries the lock needs
    /// ([`needed_brokers`]). Each host must be in the policy's allowlist.
    pub brokers: &'a [crate::config::BrokerDecl],
    /// The CA bundle a broker route trusts beyond the system roots.
    pub tls_ca: Option<String>,
    /// Files the installer reads whose text names a broker's endpoint by
    /// [`broker_placeholder`]. Rendered once the proxy runs, and restored
    /// after, so what is sealed is the placeholder, not a port.
    pub templates: &'a [PathBuf],
    /// devcroft's runtime directory for the installer, when it has one: its
    /// base names are then where `/bin/sh` and `/usr/bin/env` resolve, as in
    /// a session (`runtime::namespace`). Linux mounts them into the view;
    /// macOS redirects execs through the library written beside it.
    pub runtime: Option<&'a Path>,
}

/// How an installation ended.
#[derive(Debug)]
pub(crate) struct Finished {
    pub status: ExitStatus,
    /// The policy the process applied, with the proxy's port, for
    /// attributing a failure to it.
    pub policy: CompiledPolicy,
    /// What the installer printed in this run: the log from where it stood
    /// before the process started, since the log is appended to.
    pub output: String,
    /// The proxy's audit log, when a proxy ran this time (it is truncated
    /// when the proxy starts). `None` means no allowlist and no network.
    pub egress: Option<String>,
}

/// Runs the installer confined and waits for it.
pub(crate) fn run(req: Request<'_>) -> io::Result<Finished> {
    let Request {
        exe,
        policy,
        installer,
        staging,
        temp,
        log,
        egress_log,
        proxy_socket,
        mount_root,
        brokers,
        tls_ca,
        templates,
        runtime,
    } = req;
    let mut env = installer.env;
    refuse_credentials(&env)?;
    for key in PROXY_KEYS {
        env.remove(*key);
    }
    env.insert("TMPDIR".into(), temp.to_string_lossy().into_owned());
    env.entry("HOME".into())
        .or_insert_with(|| staging.join("home").to_string_lossy().into_owned());

    let (isolate_filesystem, isolate_network) = isolation(exe)?;

    let allow: Vec<String> = policy
        .network_allow_domain
        .iter()
        .map(|a| a.value.clone())
        .collect();
    if let Some(b) = brokers.iter().find(|b| !allow.contains(&b.host)) {
        return Err(io::Error::other(format!(
            "credentials.broker (`{}`): `{}` is not a host this materialization may reach",
            b.env, b.host
        )));
    }
    // Values are read here, from the invoking shell, and go to the proxy's
    // stdin and nowhere else, as for a session's proxy.
    let routes = brokers
        .iter()
        .enumerate()
        .map(|(i, b)| {
            Ok(crate::proxy::BrokerRoute {
                prefix: crate::proxy::broker_prefix(i),
                host: b.host.clone(),
                header: b.header.clone(),
                env: b.env.clone(),
                placeholder: b.placeholder.clone(),
                tls_ca: tls_ca.clone(),
                value: std::env::var(&b.env).map_err(|_| {
                    io::Error::other(format!(
                        "credentials.broker (`{}`): `{}` is not set in this shell, and the \
                         proxy reads the real value from it",
                        b.env, b.env
                    ))
                })?,
            })
        })
        .collect::<io::Result<Vec<_>>>()?;
    let proxy = if allow.is_empty() {
        None
    } else {
        Some(crate::proxy::spawn_at(
            exe,
            proxy_socket,
            egress_log,
            &allow,
            &routes,
            |_| Ok(()),
        )?)
    };
    drop(routes);
    let stop_proxy = || {
        if let Some((pid, _, _)) = &proxy {
            // SAFETY: signalling and reaping our own child.
            unsafe {
                libc::kill(*pid, libc::SIGTERM);
                libc::waitpid(*pid, std::ptr::null_mut(), 0);
            }
            let _ = std::fs::remove_file(proxy_socket);
        }
    };

    // `__materialize` is devcroft itself, and so is the runtime's shell an
    // installer's scripts run under: the file, never its directory.
    let policy = policy.with_keeper_exe_grant(exe.to_string_lossy().into_owned());
    let policy = match &proxy {
        Some((_, port, _)) => policy.with_proxy_port(*port).with_brokers(brokers),
        None => policy,
    };
    let plan = policy.to_capability_plan();
    if let Some((_, port, token)) = &proxy {
        // Through the relay the bridge presents the token, as for the
        // runtime and provisioning.
        let proxy_token = if isolate_network { "" } else { token.as_str() };
        env.extend(crate::proxy::client_env(*port, proxy_token));
        // The installer holds a placeholder and the route's endpoint, never
        // the value. The credential is injected only on that route: a
        // CONNECT tunnel to the host carries none, because the proxy does no
        // TLS interception. So the provider points its installer at the
        // endpoint through the installer's own mirror or URL setting.
        for (i, b) in brokers.iter().enumerate() {
            let phantom =
                crate::proxy::broker_phantom(token, b.placeholder.as_deref()).ok_or_else(|| {
                    io::Error::other(format!(
                        "credentials.broker: `{}`'s placeholder does not render",
                        b.env
                    ))
                });
            let phantom = match phantom {
                Ok(p) => p,
                Err(e) => {
                    stop_proxy();
                    return Err(e);
                }
            };
            env.insert(
                b.endpoint_env.clone(),
                crate::proxy::broker_endpoint(*port, &crate::proxy::broker_prefix(i)),
            );
            env.insert(b.env.clone(), phantom);
        }
    }
    // A provider names a broker's endpoint before the proxy has a port:
    // rendered here, in the environment and in the files it lists.
    let render = |text: &str| -> String {
        let mut out = text.to_owned();
        if let Some((_, port, token)) = &proxy {
            for i in 0..brokers.len() {
                out = out.replace(
                    &broker_placeholder(i),
                    &crate::proxy::broker_endpoint(*port, &crate::proxy::broker_prefix(i)),
                );
                // What the route accepts in place of the credential, for an
                // installer that composes the header itself (pixi's auth
                // file adds `Bearer `). Never the real value.
                out = out.replace(&broker_token_placeholder(i), token);
            }
        }
        out
    };
    for value in env.values_mut() {
        *value = render(value);
    }
    let mut restore: Vec<(PathBuf, Vec<u8>)> = Vec::new();
    for path in templates {
        let original = match std::fs::read(path) {
            Ok(bytes) => bytes,
            // An object built before the template existed (a broker added
            // since): nothing in it names the endpoint.
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => {
                stop_proxy();
                return Err(e);
            }
        };
        let rendered = render(&String::from_utf8_lossy(&original));
        if let Err(e) = std::fs::write(path, rendered) {
            stop_proxy();
            return Err(e);
        }
        restore.push((path.clone(), original));
    }
    let relay = isolate_network
        .then(|| proxy.as_ref().map(|(_, port, _)| *port))
        .flatten();

    let mut start = 0;
    let spawned = (|| {
        let mount_grants = plan
            .resolved_grants(staging)
            .map_err(|e| io::Error::other(e.to_string()))?;
        if isolate_filesystem {
            let _ = std::fs::remove_dir_all(mount_root);
            std::fs::create_dir_all(mount_root)?;
        }
        let out = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log)?;
        start = out.metadata()?.len();
        let host_home = std::env::var("HOME").map_err(|_| io::Error::other("HOME is not set"))?;
        // `/bin/sh` and `/usr/bin/env` as a session sees them: an installed
        // script's `#!/usr/bin/env node` (core node's `npm`, which mise runs
        // after installing) never reaches the host's.
        let mut env = env;
        let mut runtime_view = crate::runtime::namespace::RuntimeView::default();
        if let Some(dir) = runtime {
            let roots: Vec<PathBuf> = mount_grants.iter().map(|g| g.path.clone()).collect();
            let mut namespace = crate::runtime::namespace::compute(
                &dir.to_string_lossy(),
                &dir.join("sh"),
                Some(dir),
                &roots,
            );
            // `/bin/bash` too, for a script that names it by path (a Conda
            // post-link script). Only where the runtime has the link.
            let bash = dir.join(crate::runtime::sh::BASH_NAME);
            if bash.symlink_metadata().is_ok() {
                namespace.push((crate::runtime::sh::BASH_NAME.to_owned(), bash));
            }
            if cfg!(target_os = "linux") {
                runtime_view = crate::runtime::namespace::RuntimeView::new(
                    &crate::runtime::namespace::view_entries(&namespace, &roots),
                    dir,
                    exe,
                    &plan,
                );
            } else if crate::runtime::redirect::available()
                && let Some(parent) = dir.parent()
            {
                let lib = crate::runtime::redirect::materialize(parent)?;
                crate::runtime::owned_dir::sync_links(
                    parent,
                    crate::runtime::namespace::DIR,
                    &namespace,
                )?;
                env.insert(
                    crate::runtime::redirect::INSERT_VAR.into(),
                    lib.to_string_lossy().into_owned(),
                );
                env.insert(
                    crate::runtime::redirect::RESTORE_VAR.into(),
                    lib.to_string_lossy().into_owned(),
                );
                env.insert(
                    crate::runtime::redirect::NS_VAR.into(),
                    parent
                        .join(crate::runtime::namespace::DIR)
                        .to_string_lossy()
                        .into_owned(),
                );
            }
        }
        let request = Installer {
            program: installer.program,
            args: installer.args,
            env,
            stdout: installer.stdout,
        };
        let mut cmd = Command::new(exe);
        cmd.arg(ENTRY)
            .current_dir(staging)
            .env_clear()
            // The host's, so the plan's `~/…` denials resolve to the real
            // credential paths; the installer gets its own.
            .env("HOME", host_home)
            .env(
                "DEVCROFT_CAPABILITY_PLAN",
                serde_json::to_string(&plan).expect("CapabilityPlan serializes"),
            )
            .env(
                REQUEST_ENV,
                serde_json::to_string(&request).expect("Installer serializes"),
            )
            .stdin(Stdio::null())
            .stdout(out.try_clone()?)
            .stderr(out);
        if let Some(port) = relay {
            cmd.env("DEVCROFT_PROXY_RELAY_PORT", port.to_string())
                .env("DEVCROFT_PROXY_SOCKET", proxy_socket);
        }
        confine_on_exec(
            &mut cmd,
            Confinement {
                isolate_filesystem,
                isolate_network,
                require_route_less: false,
                mount_root: mount_root.to_path_buf(),
                mount_grants,
                proxy_socket_for_view: relay.map(|_| proxy_socket.to_path_buf()),
                project_root: staging.to_path_buf(),
                identity: None,
                runtime_view,
            },
        );
        cmd.status()
    })();
    stop_proxy();
    for (path, original) in &restore {
        let _ = std::fs::write(path, original);
    }
    if isolate_filesystem {
        let _ = std::fs::remove_dir_all(mount_root);
    }
    let status = spawned?;
    Ok(Finished {
        status,
        policy,
        output: output_since(log, start),
        egress: proxy
            .is_some()
            .then(|| std::fs::read_to_string(egress_log).ok())
            .flatten(),
    })
}

/// The log from byte `start` on, lossily: an installer's output need not be
/// UTF-8, and attribution reads only what it can.
fn output_since(log: &Path, start: u64) -> String {
    let bytes = std::fs::read(log).unwrap_or_default();
    let from = usize::try_from(start)
        .unwrap_or(usize::MAX)
        .min(bytes.len());
    String::from_utf8_lossy(&bytes[from..]).into_owned()
}

/// The error for an installation that did not succeed (C9): layer
/// `provider`, exit code 3, naming each path and host the policy refused
/// with the rule that decided it, or else the end of the installer's output,
/// and pointing to `devcroft logs`. `project` and the caller's home root the
/// policy's relative spellings (`attribution::Roots`).
pub(crate) fn failure(
    provider: &str,
    finished: &Finished,
    project: &Path,
    sandbox: &str,
) -> crate::provider::ProviderError {
    use super::attribution::{Context, Roots, denials, explain};
    let ctx = Context::Materialization { provider };
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let found = denials(
        ctx,
        &finished.output,
        finished.egress.as_deref(),
        &finished.policy,
        &Roots {
            project,
            home: home.as_deref(),
        },
        &|p| p.symlink_metadata().is_ok(),
    );
    let status = finished.status;
    let failure = match (
        status.code(),
        std::os::unix::process::ExitStatusExt::signal(&status),
    ) {
        (Some(127), _) => format!("{provider}'s installer could not be started"),
        (Some(code), _) => format!("{provider}'s installer exited with code {code}"),
        (None, Some(signal)) => format!("{provider}'s installer was killed by signal {signal}"),
        (None, None) => format!("{provider}'s installer failed ({status})"),
    };
    crate::provider::ProviderError::Materialization(explain(
        ctx,
        &failure,
        &found,
        &finished.output,
        sandbox,
    ))
}

fn egress_log_path(state: &Path) -> PathBuf {
    state.join("materialize-egress.log")
}

/// Where [`install`] puts devcroft's runtime for an installer building
/// `staging`: beside the object, under its lock. Never in the state
/// directory, whose parent the baseline denies, and never inside the object,
/// which the installer writes.
fn runtime_root(staging: &Path) -> PathBuf {
    staging.with_file_name(format!(
        ".{}.runtime",
        staging.file_name().unwrap_or_default().to_string_lossy()
    ))
}

/// The installer's whole `PATH` for an object at `staging`: the runtime's
/// directory. A provider that captures an environment from the installer
/// sees this as its tail, and replaces it.
pub(crate) fn runtime_path(staging: &Path) -> PathBuf {
    runtime_root(staging).join(crate::runtime::DIR)
}

/// Where the installer's rebuilt CA bundle is written: the sandbox's artifact
/// directory, where `up` writes the session's (`crate::trust_store`). Never
/// the sandbox's state directory, which is under devcroft's baseline-denied
/// data directory: a grant there fails the deny-overlap check.
fn installer_bundle_dir(project_root: &Path, sandbox: &str) -> PathBuf {
    crate::services::artifact_dir(project_root, sandbox)
}

/// Installs an artifact provider's object confined (C1), for `up`: runs
/// `installer` under the materialization policy `grants` describe, with its
/// output in the sandbox's log, and returns the policy it ran under, which
/// the provider seals with the object. A failed installation is attributed
/// (C9). `grants.runtime` and the installer's `PATH` are filled in here:
/// devcroft's runtime, materialized in the sandbox's state directory, and
/// nothing of the host's `PATH`.
pub(crate) fn install(
    ctx: &crate::provider::Materialization<'_>,
    mut grants: crate::policy::MaterializationGrants,
    mut installer: Installer,
    project: &Path,
    brokers: &[crate::config::BrokerDecl],
    templates: &[PathBuf],
) -> Result<CompiledPolicy, crate::provider::ProviderError> {
    use crate::provider::ProviderError;
    use std::io::Write;
    let provider = grants.provider;
    let fail = |e: io::Error| ProviderError::Materialization(format!("{provider}: {e}"));
    // `up` creates the state directory after resolution; an installation is
    // the first thing written into it, and its log is what `devcroft logs`
    // shows when it fails.
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(ctx.state)
            .map_err(fail)?;
    }
    let staging = PathBuf::from(&grants.staging);
    let runtime_root = runtime_root(&staging);
    crate::runtime::materialize(&runtime_root, ctx.exe).map_err(fail)?;
    // The installer's alone: pixi activates an environment, and mise's
    // npm wrapper runs, through `bash` by name (design, Risks). The
    // runtime's shell answers to it with bash syntax on.
    {
        let bash = runtime_path(&staging).join(crate::runtime::sh::BASH_NAME);
        let _ = std::fs::remove_file(&bash);
        std::os::unix::fs::symlink(ctx.exe, &bash).map_err(fail)?;
    }
    let runtime_dir = runtime_path(&staging);
    // The whole directory: the runtime's links, and on macOS the redirect
    // library and namespace beside them.
    grants.runtime = Some((
        crate::runtime::GENERATION,
        runtime_root.to_string_lossy().into_owned(),
    ));
    installer
        .env
        .insert("PATH".into(), runtime_dir.to_string_lossy().into_owned());
    // Linux: the host's system CA bundle, named in `SSL_CERT_FILE`, as a
    // session gets it (`crate::trust_store`). A static installer that loads
    // the system's roots (pixi) finds none otherwise: measured, reqwest
    // panics with "No CA certificates were loaded from the system". macOS
    // installers use Security.framework instead. The rebuilt bundle goes where
    // `up` writes the session's, the sandbox's artifact directory, and never
    // into `ctx.state`: that is under devcroft's baseline-denied data
    // directory, so granting a file there fails the deny-overlap check and
    // refuses every Linux materialization (measured with mise, Landlock ABI
    // 10). The artifact directory's `.gitignore` comes first, as this can be
    // the first write into the project.
    if cfg!(target_os = "linux") {
        crate::services::ignore_artifacts(ctx.project_root).map_err(fail)?;
        let bundle_dir = installer_bundle_dir(ctx.project_root, ctx.sandbox);
        let trust = crate::trust_store::resolve(&BTreeMap::new(), &[], &bundle_dir);
        grants.trust_store = trust.grants.clone();
        trust.rewrite(&mut installer.env);
    }

    let temp = PathBuf::from(&grants.temp);
    let _ = std::fs::remove_dir_all(&temp);
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&temp)
            .map_err(fail)?;
    }
    // A record of what ran, so `devcroft logs` shows which output is the
    // installer's. Attribution reads only what follows it.
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(ctx.log)
        .and_then(|mut log| {
            writeln!(
                log,
                "[materialize {provider}] $ {} {}",
                installer.program.display(),
                installer.args.join(" ")
            )
        })
        .map_err(fail)?;
    let finished = run(Request {
        exe: ctx.exe,
        policy: ctx.policy.for_materialization(&grants),
        installer,
        staging: &staging,
        temp: &temp,
        log: ctx.log,
        egress_log: &egress_log_path(ctx.state),
        proxy_socket: &ctx.state.join("materialize.sock"),
        mount_root: &ctx.state.join("materialize-view"),
        brokers,
        tls_ca: None,
        templates,
        runtime: Some(&runtime_dir),
    });
    // The proxy's log is truncated each time it starts: its records go to
    // the sandbox's log, beside the installer's output, so `devcroft logs`
    // keeps every run's.
    let egress_log = egress_log_path(ctx.state);
    if let Ok(records) = std::fs::read_to_string(&egress_log)
        && !records.is_empty()
    {
        let _ = std::fs::OpenOptions::new()
            .append(true)
            .open(ctx.log)
            .and_then(|mut log| {
                records
                    .lines()
                    .try_for_each(|l| writeln!(log, "[materialize {provider} egress] {l}"))
            });
    }
    let _ = std::fs::remove_dir_all(&temp);
    let _ = std::fs::remove_dir_all(&runtime_root);
    let finished = finished.map_err(fail)?;
    if !finished.status.success() {
        return Err(failure(provider, &finished, project, ctx.sandbox));
    }
    Ok(finished.policy)
}

/// What a provider writes where the endpoint of the broker at `index` (in
/// the list it passes to [`install`]) belongs. [`run`] replaces it once the
/// proxy runs.
pub(crate) fn broker_placeholder(index: usize) -> String {
    format!("__devcroft_broker_endpoint_{index}__")
}

/// Where the bare session token belongs, for an installer that writes the
/// broker's header itself: the route accepts `<scheme> <token>` when the
/// broker's placeholder is `<scheme> {}`. [`run`] replaces it.
pub(crate) fn broker_token_placeholder(index: usize) -> String {
    format!("__devcroft_broker_token_{index}__")
}

/// The `[[credentials.broker]]` entries whose host the materialization
/// reaches: one the lock names or a backend is measured to need (C3, C6).
/// The rest stay the sessions' business.
pub(crate) fn needed_brokers(
    brokers: &[crate::config::BrokerDecl],
    hosts: &[String],
) -> Vec<crate::config::BrokerDecl> {
    brokers
        .iter()
        .filter(|b| hosts.iter().any(|h| h.eq_ignore_ascii_case(&b.host)))
        .cloned()
        .collect()
}

/// Proxy variables the provider may have copied from the caller; only the
/// materialization proxy's own reach the installer.
const PROXY_KEYS: &[&str] = &[
    "HTTP_PROXY",
    "http_proxy",
    "HTTPS_PROXY",
    "https_proxy",
    "ALL_PROXY",
    "all_proxy",
    "NO_PROXY",
    "no_proxy",
];

/// Whether `key` or `value` carries a credential (C6). Never handed to an
/// installer: an authenticated host is served by `[[credentials.broker]]`.
pub(crate) fn credential(key: &str, value: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    let named = [
        "TOKEN",
        "PASSWORD",
        "SECRET",
        "API_KEY",
        "CREDENTIALS",
        "AUTH",
    ]
    .iter()
    .any(|w| upper.ends_with(&format!("_{w}")) || upper == *w)
        || upper.contains("NETRC");
    // `scheme://user:password@host`: a URL with userinfo.
    let userinfo = value.split_whitespace().any(|word| {
        word.split_once("://")
            .and_then(|(_, rest)| rest.split(['/', '?', '#']).next())
            .is_some_and(|authority| authority.contains('@'))
    });
    named || userinfo
}

fn refuse_credentials(env: &BTreeMap<String, String>) -> io::Result<()> {
    match env.iter().find(|(k, v)| credential(k, v)) {
        Some((key, _)) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "`{key}` carries a credential, which an installer is never handed; \
                 serve the host through [[credentials.broker]] instead"
            ),
        )),
        None => Ok(()),
    }
}

/// The mount view and network namespace, decided as `up` decides them for
/// provisioning. Linux without a mount namespace fails closed, as `up` does.
/// Without a network namespace, TCP stays confined to the proxy by Landlock,
/// and the one warning says UDP is not.
fn isolation(exe: &Path) -> io::Result<(bool, bool)> {
    if !cfg!(target_os = "linux") {
        // Seatbelt confines the process to the proxy port, UDP included.
        return Ok((false, false));
    }
    if !matches!(crate::fleet::mount::probe(exe), Ok(true)) {
        return Err(io::Error::other(
            "this host cannot create unprivileged mount namespaces, which confined \
             materialization requires (see `devcroft doctor`)",
        ));
    }
    let network = matches!(crate::fleet::netns::probe(exe), Ok(true));
    if !network {
        eprintln!(
            "devcroft: warning: materialization's network isolation is degraded on this \
             host: unprivileged network namespaces are unavailable (fallback: the \
             installer's TCP is confined to its proxy, but UDP is not, which Landlock does \
             not mediate)"
        );
    }
    Ok((true, network))
}

/// The paths a test hands [`run_for_test`].
#[cfg(feature = "test-support")]
pub struct TestPaths {
    pub staging: PathBuf,
    pub temp: PathBuf,
    pub log: PathBuf,
    pub egress_log: PathBuf,
    pub proxy_socket: PathBuf,
    pub mount_root: PathBuf,
}

/// [`run`] under the materialization policy of a manifest-less sandbox.
/// Test seam only (`crate::test_support`).
#[cfg(feature = "test-support")]
pub fn run_for_test(
    exe: &Path,
    grants: &crate::policy::MaterializationGrants,
    installer: Installer,
    paths: &TestPaths,
    brokers: &[crate::config::BrokerDecl],
) -> io::Result<(ExitStatus, CompiledPolicy)> {
    let manifest = crate::config::parse("[sandbox]\nname = \"materialize-test\"\n")
        .map_err(|e| io::Error::other(e.to_string()))?
        .0;
    let finished = run(Request {
        exe,
        policy: crate::policy::compile(&manifest).for_materialization(grants),
        installer,
        staging: &paths.staging,
        temp: &paths.temp,
        log: &paths.log,
        egress_log: &paths.egress_log,
        proxy_socket: &paths.proxy_socket,
        mount_root: &paths.mount_root,
        brokers,
        tls_ca: None,
        templates: &[],
        runtime: None,
    })?;
    Ok((finished.status, finished.policy))
}

/// [`run_for_test`], then [`failure`]'s message when the installer did not
/// succeed. Test seam only.
#[cfg(feature = "test-support")]
pub fn run_and_attribute_for_test(
    exe: &Path,
    grants: &crate::policy::MaterializationGrants,
    installer: Installer,
    paths: &TestPaths,
    provider: &str,
) -> io::Result<Option<crate::provider::ProviderError>> {
    let manifest = crate::config::parse("[sandbox]\nname = \"materialize-test\"\n")
        .map_err(|e| io::Error::other(e.to_string()))?
        .0;
    let finished = run(Request {
        exe,
        policy: crate::policy::compile(&manifest).for_materialization(grants),
        installer,
        staging: &paths.staging,
        temp: &paths.temp,
        log: &paths.log,
        egress_log: &paths.egress_log,
        proxy_socket: &paths.proxy_socket,
        mount_root: &paths.mount_root,
        brokers: &[],
        tls_ca: None,
        templates: &[],
        runtime: None,
    })?;
    Ok((!finished.status.success())
        .then(|| failure(provider, &finished, &paths.staging, "materialize-test")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_are_refused_by_name_and_in_urls() {
        for (key, value) in [
            ("GITHUB_TOKEN", "x"),
            ("NPM_TOKEN", "x"),
            ("PIP_PASSWORD", "x"),
            ("UV_INDEX_PRIVATE_PASSWORD", "x"),
            ("NETRC", "/home/u/.netrc"),
            ("PIXI_AUTH", "x"),
            ("PIP_INDEX_URL", "https://user:pass@pypi.example.com/simple"),
            ("CONDA_CHANNEL", "https://tok@conda.example.com/c"),
        ] {
            let env = BTreeMap::from([(key.to_owned(), value.to_owned())]);
            let err = refuse_credentials(&env).unwrap_err().to_string();
            assert!(err.contains(key), "{err}");
        }
    }

    #[test]
    fn only_brokers_for_reached_hosts_are_needed() {
        let broker = |host: &str| crate::config::BrokerDecl {
            host: host.into(),
            header: "Authorization".into(),
            env: format!("{}_TOKEN", host.split('.').next().unwrap().to_uppercase()),
            endpoint_env: "ENDPOINT".into(),
            placeholder: None,
        };
        let brokers = [broker("api.github.com"), broker("api.anthropic.com")];
        let needed = needed_brokers(
            &brokers,
            &["API.GITHUB.COM".to_owned(), "conda.anaconda.org".to_owned()],
        );
        assert_eq!(needed, [brokers[0].clone()]);
    }

    #[test]
    fn ordinary_variables_pass() {
        let env = BTreeMap::from(
            [
                ("HOME", "/s/home"),
                ("PATH", "/rt"),
                ("MISE_DATA_DIR", "/s/data"),
                ("PIXI_CACHE_DIR", "/s/cache"),
                ("SSL_CERT_FILE", "/etc/ssl/cert.pem"),
                ("TOKENIZERS_PARALLELISM", "false"),
                ("MIRROR", "https://example.com/a@b"),
            ]
            .map(|(k, v)| (k.to_owned(), v.to_owned())),
        );
        refuse_credentials(&env).unwrap();
    }

    /// The materialization policy of a manifest-less sandbox whose installer
    /// is handed `bundle` as its rebuilt CA bundle, as `install` does on Linux.
    fn with_installer_bundle(bundle: &Path) -> CompiledPolicy {
        let manifest = crate::config::parse("[sandbox]\nname = \"bundle-test\"\n")
            .unwrap()
            .0;
        let grants = crate::policy::MaterializationGrants {
            provider: "mise",
            staging: "/store/mise/obj".into(),
            temp: "/store/mise/obj.tmp".into(),
            inputs: Vec::new(),
            installer: "/opt/bin/mise".into(),
            runtime: None,
            host_libraries: Vec::new(),
            host_files: Vec::new(),
            trust_store: vec![bundle.to_string_lossy().into_owned()],
            project_read: None,
            lock_hosts: Vec::new(),
            backend_hosts: Vec::new(),
            broker_hosts: Vec::new(),
            keychain: crate::policy::KeychainDenial::DataProtectionOnly,
        };
        crate::policy::compile(&manifest).for_materialization(&grants)
    }

    /// Measured on Linux (Landlock ABI 10, mise): the installer's bundle was
    /// written to the sandbox's state directory, inside devcroft's
    /// baseline-denied data directory, so every Linux materialization was
    /// refused before the installer ran. The check is the same on macOS, so
    /// this runs on both: the state directory is refused, and the directory
    /// `install` now uses is not.
    #[test]
    fn the_installers_ca_bundle_is_granted_from_the_artifact_directory_not_the_state_directory() {
        let project = std::env::temp_dir().join("devcroft-bundle-dir-project");
        let name = "bundle-test";
        let bundle = "ca-bundle-0000000000000000.pem";

        let state = super::super::state::StatePaths::new(name).unwrap().root;
        let refused = with_installer_bundle(&state.join(bundle))
            .to_capability_plan()
            .to_capability_set(&project);
        assert!(
            matches!(
                refused,
                Err(crate::policy::CapabilitySetError::DenyOverlapsAllow { ref allow, .. })
                    if allow.ends_with(bundle)
            ),
            "a bundle in the state directory must fail the deny-overlap check: {:?}",
            refused.err()
        );

        let dir = installer_bundle_dir(&project, name);
        assert_eq!(dir, crate::services::artifact_dir(&project, name));
        let granted = with_installer_bundle(&dir.join(bundle))
            .to_capability_plan()
            .to_capability_set(&project);
        assert!(
            !matches!(
                granted,
                Err(crate::policy::CapabilitySetError::DenyOverlapsAllow { .. })
            ),
            "a bundle in the artifact directory must not overlap a denial: {:?}",
            granted.err()
        );
    }
}
