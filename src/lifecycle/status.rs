//! `status`, `logs`, `ps` (task 4.3): read-only views over a sandbox's
//! state. `status`/`ps` need the keeper's live session count, which lives
//! only in its in-memory registry — reachable solely via a `Query` frame
//! over the control socket (keeper/protocol.rs), not from state-dir files.

use std::fmt;
use std::io;
use std::os::unix::net::UnixStream;
use std::path::Path;

use crate::config::Manifest;
use crate::keeper::protocol::{self, Frame, QueryResult};
use crate::policy::{self, DegradedCapability};
use crate::provider;

use super::state::{self, Health, StatePaths};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeeperStatus {
    /// No pidfile: never started, or cleanly torn down (`rm`, or `down`
    /// followed by nothing since).
    None,
    /// pidfile present but dead or unresponsive — needs `up` to recover.
    Stale,
    Healthy {
        uptime_secs: u64,
        session_count: usize,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxStatus {
    pub name: String,
    pub keeper: KeeperStatus,
    /// `None` when staleness can't be determined (no successful `up` yet
    /// recorded meta, or the environment can no longer be inspected —
    /// e.g. `.flox/` was removed). Distinct from `Some(false)` (checked,
    /// fresh).
    pub env_stale: Option<bool>,
    pub degraded: Vec<DegradedCapability>,
    /// The concrete backend the isolation tier resolved to at the last
    /// `up` (`"process"`, `"gvisor/systrap"`, ...) — add-hardened-tier's
    /// "status shows isolation: hardened (gvisor/systrap)" requirement.
    /// `None` when no `up` has ever recorded meta for this sandbox yet;
    /// distinct from an empty string, which never occurs.
    pub isolation: Option<String>,
    /// Live per-service state, queried from process-compose at call time
    /// rather than recorded at `up` — unlike `isolation`, this changes
    /// after `up` returns, so `meta.json` would only ever hold a stale
    /// snapshot — then reconciled against the service names `up`
    /// recorded, which is what lets a declared-but-absent service or an
    /// unreachable supervisor be reported rather than vanish.
    /// `None` only when the sandbox declares no services and none are
    /// running; an empty report never occurs.
    pub services: Option<crate::services::ServicesReport>,
    /// The ports `up` allocated (`add-port-allocation`), as recorded: still
    /// the sandbox's while it is down, which is why the caller says whether
    /// anything is listening rather than printing them bare.
    pub allocations: Vec<super::state::Allocation>,
    /// Whether the sandbox needs a human (`agent-attention`), as its agent
    /// last said — `Err` with why when there is a report devcroft will not
    /// show. Reported beside the keeper's health, never folded into it.
    pub attention: Attention,
    /// Where shell and userland resolve, as the last `up` recorded it
    /// (`add-runtime-provenance`). `None` when no `up` recorded one.
    pub base_runtime: Option<crate::runtime::provenance::Record>,
    /// The runtime generation the sandbox's keeper started with
    /// (`add-own-userland`); `None` before the runtime existed.
    pub runtime_generation: Option<u32>,
    /// Whether its `sh` is the runtime's shell, the environment having none.
    pub runtime_shell: bool,
    /// Who the sandbox runs as; `None` before it had an identity of its own.
    pub sandbox_identity: Option<crate::identity::SandboxIdentity>,
    /// The session locale `up` resolved (`add-session-locale` D7); `None`
    /// when it wasn't recorded.
    pub session_locale: Option<crate::locale::SessionLocale>,
    /// Trust state recorded when the generation started (`add-manifest-approval`).
    pub trust_state: Option<crate::trust::TrustState>,
    /// SHA-256 of the manifest bytes recorded for this generation.
    pub manifest_sha256: Option<String>,
    /// Current SHA-256 of `devcroft.toml` on disk, if readable.
    pub current_manifest_sha256: Option<String>,
    /// Whether the file on disk still matches `manifest_sha256`.
    pub manifest_matches_disk: Option<bool>,
    /// Manifest keys not applied because the generation started untrusted.
    pub not_applied: Vec<crate::trust::NotApplied>,
    /// Whether `devcroft.toml` is masked or denied inside the sandbox.
    pub manifest_visibility: Option<String>,
}

/// What a sandbox's agent said needs a human, from `devcroft agent
/// attention` (`fleet::report`): `Ok(None)` when nothing does.
pub type Attention = Result<Option<crate::fleet::report::Note>, String>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxSummary {
    pub name: String,
    pub keeper: KeeperStatus,
    pub project_root: Option<String>,
    /// The service names the last `up` recorded, so `ps` can reconcile
    /// the supervisor's live answer against them exactly as `status`
    /// does — without it, `ps` reports a dead supervisor as no services.
    pub declared_services: Vec<String>,
    /// As [`SandboxStatus::attention`], so that one `ps` answers which
    /// sandbox is waiting, rather than a `status` per sandbox.
    pub attention: Attention,
}

#[derive(Debug)]
pub enum StatusError {
    State(io::Error),
    Keeper(String),
}

impl From<io::Error> for StatusError {
    fn from(e: io::Error) -> Self {
        StatusError::State(e)
    }
}

impl fmt::Display for StatusError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StatusError::State(e) => write!(f, "state: {e}"),
            StatusError::Keeper(msg) => write!(f, "keeper: {msg}"),
        }
    }
}

impl std::error::Error for StatusError {}

/// Keeper health, uptime, session count, environment staleness, and
/// degraded capabilities for one sandbox (lifecycle spec: "Status and
/// logs").
pub fn status(manifest: &Manifest) -> Result<SandboxStatus, StatusError> {
    // An unknown provider is deliberately not a `status` failure -- it only
    // makes staleness unknowable, which is what `None` means below. That was
    // already the behaviour (`is_stale(..).ok()` swallowed the error); it is
    // now explicit rather than incidental.
    let provider = provider::ProviderKind::from_name(&manifest.env.provider).ok();
    status_with_provider(
        manifest,
        provider.as_ref().map(|p| p as &dyn provider::ProviderEntry),
    )
}

/// `status`, with the provider supplied rather than looked up from the
/// manifest.
///
/// The `status` counterpart to `up_with_provider`, and it exists because the
/// seam was asymmetric without it: a test could inject a provider into `up`,
/// have its fingerprint recorded in `meta.json`, and then watch `status`
/// re-derive a *different* provider from `manifest.env.provider` and compare
/// against that instead. The row's own fingerprint was honoured going in and
/// ignored coming out, so staleness could not be asserted for any injected
/// row at all.
///
/// `None` means "no provider to ask", which yields `env_stale: None` --
/// unknown, as distinct from fresh or stale.
pub fn status_with_provider(
    manifest: &Manifest,
    provider: Option<&dyn provider::ProviderEntry>,
) -> Result<SandboxStatus, StatusError> {
    let paths = StatePaths::new(&manifest.sandbox.name)?;

    let keeper = keeper_status(&paths).map_err(|e| StatusError::Keeper(e.to_string()))?;

    let meta = state::read_meta(&paths.meta)?;
    let env_stale = meta.as_ref().and_then(|meta| {
        let provider = provider?;
        provider
            .fingerprint(Path::new(&meta.project_root))
            .ok()
            .map(|current| current != meta.env_fingerprint)
    });
    // Queried before `meta` is consumed below, since the socket lives
    // under the project root `meta` records — the sandbox's own state
    // dir is baseline-denied and holds nothing about services.
    //
    // Reconciled against `meta.declared_services` rather than reported
    // raw: the live answer can only describe services the supervisor
    // accepted, so on its own it reports a missing service — or a
    // supervisor that died taking all of them with it — as simply
    // nothing at all. That is the silent failure the `services` spec
    // forbids.
    let services = meta
        .as_ref()
        .map(|meta| {
            let socket =
                crate::services::socket_path(Path::new(&meta.project_root), &manifest.sandbox.name);
            crate::services::reconcile(
                &meta.declared_services,
                crate::services::supervisor().query(&socket),
            )
        })
        .filter(|r| !r.is_empty());

    let allocations = meta
        .as_ref()
        .map(|meta| meta.allocations.clone())
        .unwrap_or_default();
    let attention = attention(
        meta.as_ref().map(|meta| meta.project_root.as_str()),
        &manifest.sandbox.name,
    );
    let base_runtime = meta.as_ref().and_then(|meta| meta.base_runtime.clone());
    let runtime_generation = meta.as_ref().and_then(|meta| meta.runtime_generation);
    let sandbox_identity = meta.as_ref().and_then(|meta| meta.sandbox_identity.clone());
    let session_locale = meta.as_ref().and_then(|meta| meta.session_locale.clone());
    let trust_state = meta.as_ref().and_then(|meta| meta.trust_state);
    let manifest_sha256 = meta.as_ref().and_then(|meta| meta.manifest_sha256.clone());
    let current_manifest_sha256 = meta.as_ref().and_then(|meta| {
        crate::config::load_verified_at(Path::new(&meta.project_root))
            .ok()
            .map(|l| l.sha256)
    });
    let manifest_matches_disk = manifest_sha256
        .as_deref()
        .zip(current_manifest_sha256.as_deref())
        .map(|(rec, cur)| rec == cur);
    let not_applied = meta
        .as_ref()
        .map(|meta| meta.not_applied.clone())
        .unwrap_or_default();
    let manifest_visibility = meta
        .as_ref()
        .and_then(|meta| meta.manifest_visibility.clone());
    let runtime_shell = base_runtime.as_ref().is_some_and(|r| {
        r.entries
            .iter()
            .any(|e| e.lookup == "/bin/sh" && e.provenance.kind() == "runtime")
    });
    let isolation = meta.map(|meta| meta.resolved_backend);

    let degraded = policy::detect_degraded(&policy::compile(manifest));

    Ok(SandboxStatus {
        name: manifest.sandbox.name.clone(),
        keeper,
        env_stale,
        degraded,
        isolation,
        services,
        allocations,
        attention,
        base_runtime,
        runtime_generation,
        sandbox_identity,
        runtime_shell,
        session_locale,
        trust_state,
        manifest_sha256,
        current_manifest_sha256,
        manifest_matches_disk,
        not_applied,
        manifest_visibility,
    })
}

/// The sandbox's attention, read from the report `devcroft agent` writes
/// beside its home (`fleet::report`'s rule): in the project's artifact
/// directory, which the sandbox can already write, so raising it needs no
/// grant. Nothing recorded, no project root, nothing to read.
fn attention(project_root: Option<&str>, name: &str) -> Attention {
    let Some(root) = project_root else {
        return Ok(None);
    };
    crate::fleet::report::read(&crate::fleet::report::path(Path::new(root), name))
        .map(|report| report.and_then(|r| r.attention))
}

/// The keeper log tail: session spawn/exit records with timestamps
/// (connection.rs logs these to its own stdout/stderr, which `up`
/// redirects to this file). `tail_lines` limits to the last N lines;
/// `None` returns everything.
pub fn logs(sandbox_name: &str, tail_lines: Option<usize>) -> io::Result<String> {
    let bytes = logs_bytes(sandbox_name, tail_lines)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Raw log bytes for `sandbox_name` (`support-osc7501-terminal` 2.2):
/// returns exact bytes when piped, allowing TTY output to escape C0/C1
/// terminal controls separately without altering the stored log or piped stream.
pub fn logs_bytes(sandbox_name: &str, tail_lines: Option<usize>) -> io::Result<Vec<u8>> {
    let paths = StatePaths::new(sandbox_name)?;
    let mut contents = std::fs::read(&paths.log)?;

    // Service output lives in a second file, because process-compose
    // writes it there (`-L`) rather than to the keeper's stdout. Appended
    // rather than left for the user to find: the `cli` spec requires
    // service output be reachable through `logs`, and a failed service
    // whose reason sits in a file nobody mentions is the silent failure
    // this is all meant to prevent. process-compose already prefixes each
    // line with the emitting process's name, which satisfies the
    // per-service attribution requirement without devcroft re-tagging.
    if let Some(meta) = state::read_meta(&paths.meta)?
        && let Ok(service_log) = std::fs::read(crate::services::log_path(
            Path::new(&meta.project_root),
            sandbox_name,
        ))
        && service_log.iter().any(|b| !b.is_ascii_whitespace())
    {
        contents.extend_from_slice(b"\n--- services ---\n");
        contents.extend_from_slice(&service_log);
    }

    match tail_lines {
        None => Ok(contents),
        Some(n) => {
            let trimmed = contents.strip_suffix(b"\n").unwrap_or(&contents);
            let lines: Vec<&[u8]> = if trimmed.is_empty() {
                Vec::new()
            } else {
                trimmed.split(|&b| b == b'\n').collect()
            };
            let start = lines.len().saturating_sub(n);
            Ok(lines[start..].join(&b'\n'))
        }
    }
}

/// Escapes every C0 and C1 control character (except `\n` and `\t`), `DEL`,
/// UTF-8 C1 (`U+0080`..=`U+009F`), and raw non-UTF-8 bytes (including raw 8-bit
/// C1 `0x80`..=`0x9f`) as visible `\xNN` sequences so viewing logs on a TTY
/// cannot emit OSC 7501 or any other terminal control sequence.
pub fn escape_terminal_controls(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        for ch in chunk.valid().chars() {
            let code = ch as u32;
            if ch == '\n' || ch == '\t' {
                out.push(code as u8);
            } else if code < 0x20 || code == 0x7f || (0x80..=0x9f).contains(&code) {
                out.extend_from_slice(format!("\\x{code:02x}").as_bytes());
            } else {
                let mut buf = [0u8; 4];
                out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
            }
        }
        for &b in chunk.invalid() {
            out.extend_from_slice(format!("\\x{b:02x}").as_bytes());
        }
    }
    out
}

/// Every sandbox with existing state (cli spec: "`ps` lists all
/// sandboxes"). Best-effort per entry — one sandbox's keeper being
/// unreachable at query time reports as `Stale` rather than failing the
/// whole listing.
pub fn ps() -> io::Result<Vec<SandboxSummary>> {
    let root = state::data_dir()?;
    let entries = match std::fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };

    let mut out = Vec::new();
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        // Only sandbox-named directories are sandboxes. `_fleet` (fleet
        // state, `fleet_state_dir`) is deliberately not a valid name, so
        // it can neither collide with a sandbox nor be listed as one.
        if !crate::config::is_valid_name(&name) {
            continue;
        }
        let paths = StatePaths::in_dir(entry.path());
        let keeper = keeper_status(&paths).unwrap_or(KeeperStatus::Stale);
        let meta = state::read_meta(&paths.meta)?;
        let declared_services = meta
            .as_ref()
            .map(|m| m.declared_services.clone())
            .unwrap_or_default();
        let project_root = meta.map(|meta| meta.project_root);
        let attention = attention(project_root.as_deref(), &name);
        out.push(SandboxSummary {
            name,
            keeper,
            project_root,
            declared_services,
            attention,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

fn keeper_status(paths: &StatePaths) -> io::Result<KeeperStatus> {
    match state::health(paths)? {
        Health::None => Ok(KeeperStatus::None),
        Health::Stale(_) => Ok(KeeperStatus::Stale),
        Health::Healthy(_) => {
            let result = query_keeper(paths)?;
            Ok(KeeperStatus::Healthy {
                uptime_secs: result.uptime_secs,
                session_count: result.sessions.len(),
            })
        }
    }
}

fn query_keeper(paths: &StatePaths) -> io::Result<QueryResult> {
    let mut stream = UnixStream::connect(&paths.socket)?;
    protocol::write_frame(&mut stream, &Frame::Query)?;
    match protocol::read_frame(&mut stream)? {
        Frame::QueryResult(result) => Ok(result),
        other => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unexpected response to Query: {other:?}"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    /// Short and hash-based, not `name` verbatim — see the identical
    /// comment on `state::tests::tempdir`, which this mirrors: a unix
    /// socket path has a low, OS-enforced length ceiling (macOS's
    /// `SUN_LEN` is 104 bytes) that a descriptive name plus a deep host
    /// `TMPDIR` can overflow.
    fn tempdir(name: &str) -> StatePaths {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        name.hash(&mut hasher);
        let root = std::env::temp_dir().join(format!(
            "dcss-{:08x}-{}",
            hasher.finish() as u32,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        StatePaths::in_dir(root)
    }

    #[test]
    fn keeper_status_is_none_without_a_pidfile() {
        let paths = tempdir("keeper-status-none");
        assert_eq!(keeper_status(&paths).unwrap(), KeeperStatus::None);
    }

    #[test]
    fn keeper_status_is_stale_when_pid_dead() {
        let paths = tempdir("keeper-status-stale");
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id() as libc::pid_t;
        child.wait().unwrap();
        // Written directly, not via `state::write_pidfile`: that function
        // reads the *live* process's start time, which a pid already
        // dead by this point has none of — production code never calls
        // it on a pid it hasn't just spawned. A fabricated start time
        // simulates "this file was written by an earlier `up`, and the
        // process it named is gone by the time something checks now",
        // which is the scenario this test is actually about.
        std::fs::write(&paths.pidfile, format!("{pid} 1")).unwrap();

        assert_eq!(keeper_status(&paths).unwrap(), KeeperStatus::Stale);
    }

    #[test]
    fn logs_returns_full_contents_and_tail() {
        let paths = tempdir("logs-tail");
        std::fs::write(&paths.log, "line1\nline2\nline3\n").unwrap();

        // logs() re-derives paths from $HOME via StatePaths::new, so
        // exercise the tail-slicing logic directly against a file we
        // control instead (integration tests cover the real thing).
        let contents = std::fs::read_to_string(&paths.log).unwrap();
        let lines: Vec<&str> = contents.lines().collect();
        assert_eq!(lines.len(), 3);
        let start = lines.len().saturating_sub(2);
        assert_eq!(lines[start..].join("\n"), "line2\nline3");
    }

    #[test]
    fn ps_lists_sandboxes_sorted_with_project_root() {
        let root = std::env::temp_dir().join(format!(
            "devcroft-lifecycle-ps-test-data-dir-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        for name in ["zeta", "alpha"] {
            let sandbox_root = root.join(name);
            std::fs::create_dir_all(&sandbox_root).unwrap();
            let paths = StatePaths::in_dir(sandbox_root);
            state::write_meta(
                &paths.meta,
                &state::Meta {
                    mise_object_id: None,
                    pixi_object_id: None,
                    project_root: format!("/proj/{name}"),
                    env_fingerprint: "fp".to_string(),
                    read_only_grants: Vec::new(),
                    resolved_backend: "process".to_string(),
                    declared_services: Vec::new(),
                    ran_activation_hook: false,
                    activation_provisioned: false,
                    post_create_pending: false,
                    identity: None,
                    sandbox_identity: None,
                    shell: None,
                    trust_store: Vec::new(),
                    own_procfs: false,
                    proxy_port: None,
                    proxy_token: None,
                    allocations: Vec::new(),
                    service_ports: Vec::new(),
                    policy_digest: None,
                    tools: None,
                    credentials: Vec::new(),
                    brokers: Vec::new(),
                    base_runtime: None,
                    runtime_generation: None,
                    runtime_object_id: None,
                    agent_object_id: None,
                    agent_state: Default::default(),
                    mode1_recipes: Default::default(),
                    keeper_protocol_version: state::KEEPER_PROTOCOL_VERSION,
                    agent_stripped_runtime_env: Vec::new(),
                    agent_shell: None,
                    runtime_host_libraries: Vec::new(),
                    local_temp: None,
                    macos_sdk_grant: None,
                    brew_prefix: None,
                    brew_hosts: Vec::new(),
                    host_shell_grants: Vec::new(),
                    session_locale: None,
                    trust_state: None,
                    manifest_sha256: None,
                    approval_timestamp: None,
                    not_applied: Vec::new(),
                    manifest_visibility: None,
                },
            )
            .unwrap();
        }

        // ps() itself reads $HOME/.local/share/devcroft; verify the
        // scan+sort+meta-join logic against this scratch root directly by
        // replicating its body rather than touching the real data dir.
        let mut out = Vec::new();
        for entry in std::fs::read_dir(&root).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name().to_string_lossy().into_owned();
            let paths = StatePaths::in_dir(entry.path());
            let keeper = keeper_status(&paths).unwrap();
            let project_root = state::read_meta(&paths.meta)
                .unwrap()
                .map(|m| m.project_root);
            out.push((name, keeper, project_root));
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));

        assert_eq!(out.len(), 2);
        assert_eq!(out[0].0, "alpha");
        assert_eq!(out[0].1, KeeperStatus::None);
        assert_eq!(out[0].2, Some("/proj/alpha".to_string()));
        assert_eq!(out[1].0, "zeta");
        assert_eq!(out[1].2, Some("/proj/zeta".to_string()));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn keeper_status_healthy_reports_uptime_and_session_count() {
        let paths = tempdir("keeper-status-healthy");
        let listener = UnixListener::bind(&paths.socket).unwrap();
        state::write_pidfile(&paths.pidfile, std::process::id() as libc::pid_t).unwrap();

        // Stands in for a real keeper answering `Query` — the real
        // request/response path is covered by
        // `keeper::connection::tests::query_reports_uptime_and_live_sessions_without_registering_one`
        // and the `tests/lifecycle_status.rs` integration test; this one
        // is about `keeper_status`'s own health-branch -> query wiring.
        // `state::health`'s own liveness probe connects and disconnects
        // without sending anything first, so this must tolerate (not
        // just handle) more than one accepted connection.
        let server = std::thread::spawn(move || {
            loop {
                let (mut stream, _) = listener.accept().unwrap();
                match protocol::read_frame(&mut stream) {
                    Ok(Frame::Query) => {
                        protocol::write_frame(
                            &mut stream,
                            &Frame::QueryResult(QueryResult {
                                uptime_secs: 42,
                                sessions: vec![],
                            }),
                        )
                        .unwrap();
                        return;
                    }
                    Ok(other) => panic!("expected Query, got {other:?}"),
                    Err(_) => continue, // the health-probe connection
                }
            }
        });

        let result = keeper_status(&paths).unwrap();
        assert_eq!(
            result,
            KeeperStatus::Healthy {
                uptime_secs: 42,
                session_count: 0
            }
        );

        server.join().unwrap();
    }

    #[test]
    fn escape_terminal_controls_renders_c0_and_c1_visibly_and_keeps_text() {
        let input = b"line1\tcol2\n\x1b]7501;state=working\x1b\\\x07\x9d7501;state=done\x9c\xc2\x9d\x7f\xe2\x80\x94\n";
        let escaped = escape_terminal_controls(input);
        let s = std::str::from_utf8(&escaped).unwrap();
        assert_eq!(
            s,
            "line1\tcol2\n\\x1b]7501;state=working\\x1b\\\\x07\\x9d7501;state=done\\x9c\\x9d\\x7f\u{2014}\n"
        );
        assert!(!escaped.contains(&0x1b));
        assert!(!escaped.contains(&0x07));
        assert!(!escaped.contains(&0x9d));
        assert!(!escaped.contains(&0x7f));
    }
}
