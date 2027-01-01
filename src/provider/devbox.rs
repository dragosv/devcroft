//! The `devbox` provider (add-devbox-provider): resolves a devbox
//! project's activated environment, host-side, before any sandbox
//! restriction (design.md decision 2) — the third closure-tier provider,
//! sharing capture/diff/fingerprint machinery with `flox.rs`/`nix.rs` via
//! `provider::capture`. Captures via `devbox shellenv --pure`, evaluated
//! in a controlled shell, never `devbox run`: only the former avoids
//! executing the project's `shell.init_hook` (design.md decisions 1–2 —
//! measured against devbox 0.18.0, not read from documentation).

use super::capture;
use super::{Provider, ProviderError, Resolution};
use crate::paths::resolve_on_path;
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct DevboxProvider;

impl Provider for DevboxProvider {
    /// Resolve a devbox environment: verify `devbox.json` exists, then
    /// `devbox`, then Nix (devbox's own precondition, design.md decision
    /// 4), then that every declared package has a lockfile entry (design.md
    /// decision 1b), then capture activation via `shellenv --pure` and
    /// derive read-only store grants exactly as `flox.rs`/`nix.rs` do
    /// (design.md decision 1a — the coarse `/nix/store` grant already
    /// covers what the profile symlink resolves to).
    fn resolve(&self, project_root: &Path) -> Result<Resolution, ProviderError> {
        ensure_project_present(project_root)?;
        let devbox_bin = resolve_on_path("devbox").ok_or(ProviderError::MissingBinary {
            provider: "devbox",
            hint: "devcroft doctor",
        })?;
        ensure_nix_usable()?;
        ensure_everything_locked(project_root)?;

        // The lockfile as it was *before* capture. Compared again after,
        // because the precondition above cannot see every entry devbox
        // needs — see `restore_lock_if_capture_resolved`.
        let lock_before = read_lock(project_root);

        let baseline = capture::canonical_base_env()?;
        let activated = capture_activated_env(&devbox_bin, project_root, &baseline)?;
        let activation_script = capture_init_hook(&devbox_bin, project_root, &baseline)?;
        restore_lock_if_capture_resolved(project_root, &lock_before)?;
        let services = capture_plugin_services(project_root)?;

        Ok(Resolution {
            env: capture::changed_env(&baseline, &activated),
            unset: capture::unset_env(&baseline, &activated),
            read_only_grants: capture::store_grants(&activated),
            // Read from the plugin configs devbox has already written
            // (`add-devbox-services`) — never through `devbox services
            // ls`, which executes `shell.init_hook`.
            //
            // The contract argument, kept because the decision was made
            // *against* it rather than because it was refuted: these are
            // the plugin author's declarations, not the project's.
            // Someone writing `"packages": ["postgresql"]` has not
            // described a service. `docs/decisions.md` holds the
            // reasoning.
            services,
            // Structurally false here, not merely unencountered: `shellenv`
            // never executes `shell.init_hook`, in any variant including
            // `--init-hook` (which only appends a source line to the
            // emitted text) — measured, design.md decision 2. Asserted by
            // a test (devbox_shellenv_does_not_run_the_init_hook) rather
            // than trusted as a property of devbox in general, since a
            // future switch to `devbox run` would silently reintroduce it.
            ran_activation_hook: false,
            // Captured as data and run **inside** the sandbox, the same
            // way flox's `[hook].on-activate` and devenv's `enterShell`
            // are (`add-devbox-services`). This used to be `None`, on
            // the reasoning that a hook devcroft never runs needs no
            // deferring — true, and it made every plugin service that
            // sets up in the hook fail. mariadb was the case: its
            // `setup_db.sh` runs `mysql_install_db`, so without this the
            // datadir is never created and `mariadbd` has nothing to
            // start against.
            activation_script,
        })
    }
}

/// devbox's init hook, as data (`add-devbox-services`).
///
/// **Why this exists at all.** `shellenv --pure` is what makes devbox
/// pass criterion 4 — it never runs project code — and it is also what
/// omits the setup devbox's own plugin services depend on. The `mysql`
/// plugin's `setup_db.sh` runs `mysql_install_db`; skip it and
/// `mariadbd` has no data directory to start against. The property that
/// makes capture safe is the property that breaks the services.
///
/// The way out is the one flox forced into existence: capture the hook
/// as data at `up`, run it **inside** the sandbox after restriction.
///
/// **How the text is obtained.** `shellenv --init-hook` emits a `source`
/// line naming a generated script — it does not run it (measured: zero
/// executions against a sentinel). That script holds both the plugin's
/// setup invocation and the project's own `init_hook`. The path is read
/// from devbox's own output rather than hardcoded, so devbox moving the
/// file breaks here loudly instead of silently reading nothing.
fn capture_init_hook(
    devbox_bin: &Path,
    project_root: &Path,
    base: &BTreeMap<String, String>,
) -> Result<Option<String>, ProviderError> {
    let output = Command::new(devbox_bin)
        .arg("shellenv")
        .arg("--pure")
        .arg("--init-hook")
        .current_dir(project_root)
        .env_clear()
        .envs(base)
        .output()
        .map_err(|e| {
            ProviderError::ResolutionFailed(format!("running `devbox shellenv --init-hook`: {e}"))
        })?;

    if !output.status.success() {
        return Err(ProviderError::ResolutionFailed(format!(
            "`devbox shellenv --pure --init-hook` exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }

    let emitted = String::from_utf8_lossy(&output.stdout);
    let Some(path) = hook_script_path(&emitted) else {
        // No hook declared and no plugin contributing one: nothing to
        // defer. Distinct from "devbox stopped emitting the line", which
        // would be a shape change — but the two are indistinguishable
        // from here, so the honest report is "none found" rather than an
        // invented error.
        return Ok(None);
    };

    let script = std::fs::read_to_string(&path).map_err(|e| {
        ProviderError::ResolutionFailed(format!(
            "reading the init hook devbox emitted at {}: {e}",
            path.display()
        ))
    })?;
    Ok(match script.trim().is_empty() {
        true => None,
        false => Some(script),
    })
}

/// The path out of `shellenv --init-hook`'s `. "…";` source line.
fn hook_script_path(emitted: &str) -> Option<PathBuf> {
    emitted.lines().find_map(|line| {
        let rest = line.trim().strip_prefix(". ")?;
        let quoted = rest.trim_end_matches(';').trim();
        let path = quoted.strip_prefix('"')?.strip_suffix('"')?;
        Some(PathBuf::from(path))
    })
}

/// The services devbox's plugins declare for this project
/// (`add-devbox-services`).
///
/// **Where they come from, and why that was a decision.** devbox has no
/// service schema in `devbox.json`: a package name activates a plugin,
/// and the plugin writes a process-compose config under
/// `.devbox/virtenv/<package>/`. So these declarations are the *plugin
/// author's* rather than the project's — someone writing
/// `"packages": ["postgresql"]` has not described a service. Supervising
/// them anyway is the project owner's decision, recorded in
/// `docs/decisions.md` together with the argument it was made against.
///
/// **Read, never asked for.** `devbox services ls` would list them and
/// executes `shell.init_hook` doing so — sentinel-measured, against
/// `devbox install` and `devbox shellenv --pure` which execute nothing.
/// The files are already on disk after installation, and reading a file
/// executes nothing, so enumeration costs no project code. A full `up`
/// through this path runs the hook zero times, which is the property the
/// whole feature rests on.
fn capture_plugin_services(project_root: &Path) -> Result<super::ServiceSupport, ProviderError> {
    let virtenv = project_root.join(".devbox/virtenv");
    let Ok(entries) = std::fs::read_dir(&virtenv) else {
        // No plugin ever installed. Supported with none declared, never
        // `Unsupported` — a manifest asking for services must be able to
        // fail loudly rather than start nothing.
        return Ok(super::ServiceSupport::Declared(Vec::new()));
    };

    // The declared package set decides, not the directory listing
    // (design.md decision 5). Measured: removing a package leaves its
    // plugin directory and its config behind, so `.devbox/virtenv/`
    // records what was *ever* installed. Without this filter, removing
    // `postgresql` would leave every later `up` starting a postgres the
    // project no longer asks for.
    let declared: BTreeSet<String> = declared_package_keys(project_root)?
        .into_iter()
        .map(|key| package_base_name(&key))
        .collect();

    let mut plugins: Vec<(String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !declared.contains(&name) {
            // Stale cache for a package the project removed. Skipped
            // rather than refused: it is not a declaration devcroft
            // failed to understand, and refusing would make `up` fail
            // until the user cleaned a directory devbox owns.
            continue;
        }
        let config = entry.path().join("process-compose.yaml");
        if config.is_file() {
            plugins.push((name, config));
        }
    }
    // Sorted, so the resolved service list does not depend on directory
    // iteration order.
    plugins.sort();

    let mut declared_services = Vec::new();
    for (plugin, config) in plugins {
        declared_services.extend(parse_plugin_config(&plugin, &config)?);
    }
    Ok(super::ServiceSupport::Declared(declared_services))
}

/// `ripgrep@latest` -> `ripgrep`. Plugin directories are named for the
/// package, without its version.
fn package_base_name(key: &str) -> String {
    key.split('@').next().unwrap_or(key).to_string()
}

/// One plugin's process-compose config, translated.
///
/// A plugin may declare several processes — `nginx` declares three,
/// `mysql` two — so this yields zero or more services.
fn parse_plugin_config(
    plugin: &str,
    config: &Path,
) -> Result<Vec<super::ServiceDecl>, ProviderError> {
    let raw = std::fs::read_to_string(config).map_err(|e| {
        ProviderError::ResolutionFailed(format!("reading {}: {e}", config.display()))
    })?;
    let parsed: PluginConfig = serde_norway::from_str(&raw).map_err(|e| {
        ProviderError::ResolutionFailed(format!(
            "parsing {} (devbox plugin `{plugin}`): {e}",
            config.display()
        ))
    })?;

    // A top-level key applies to every process in the file (process-compose
    // has a global `environment`, for one), so dropping it changes all of
    // them at once.
    if let Some(field) = super::first_declared_unconsumed("", &parsed.rest) {
        return Err(ProviderError::ResolutionFailed(format!(
            "devbox plugin `{plugin}` declares top-level `{field}` in {}, which devcroft \
             cannot carry: it is not part of the plugin schema devcroft reads (`processes`). \
             devcroft refuses rather than starting services that differ from what the plugin \
             declared",
            config.display()
        )));
    }

    let mut out = Vec::new();
    for (name, process) in parsed.processes {
        out.push(translate_plugin_process(plugin, &name, process)?);
    }
    Ok(out)
}

/// A plugin's process-compose config, as far as devcroft reads it.
///
/// Every field the surveyed plugins use is named, including the ones
/// that only round-trip — a field devcroft does not mention would be
/// dropped by serde without anyone noticing, which is the silence
/// `fix-lossy-service-translation` exists to remove.
#[derive(serde::Deserialize)]
struct PluginConfig {
    #[serde(default)]
    processes: BTreeMap<String, PluginProcess>,
    /// process-compose's config schema version. Named so it is not
    /// mistaken for a declaration devcroft dropped; it describes the file,
    /// not any service.
    #[serde(default, rename = "version")]
    _version: serde_json::Value,
    /// Whatever this struct does not name — see `provider::Unconsumed`.
    #[serde(flatten)]
    rest: super::Unconsumed,
}

#[derive(serde::Deserialize)]
struct PluginProcess {
    command: String,
    #[serde(default)]
    is_daemon: bool,
    #[serde(default)]
    shutdown: Option<PluginShutdown>,
    #[serde(default)]
    availability: Option<PluginAvailability>,
    #[serde(default)]
    readiness_probe: Option<PluginReadiness>,
    #[serde(default)]
    environment: Vec<String>,
    #[serde(default)]
    working_dir: Option<String>,
    #[serde(default)]
    depends_on: BTreeMap<String, serde_norway::Value>,
    /// Whatever this struct does not name — see `provider::Unconsumed`.
    #[serde(flatten)]
    rest: super::Unconsumed,
}

#[derive(serde::Deserialize)]
struct PluginShutdown {
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    signal: Option<i32>,
    #[serde(default)]
    timeout: Option<u64>,
    /// Whatever this struct does not name — see `provider::Unconsumed`.
    #[serde(flatten)]
    rest: super::Unconsumed,
}

#[derive(serde::Deserialize)]
struct PluginAvailability {
    #[serde(default)]
    restart: Option<String>,
    #[serde(default)]
    max_restarts: Option<u32>,
    /// Whatever this struct does not name — see `provider::Unconsumed`.
    #[serde(flatten)]
    rest: super::Unconsumed,
}

#[derive(serde::Deserialize)]
struct PluginReadiness {
    #[serde(default)]
    exec: Option<PluginReadinessExec>,
    #[serde(default)]
    http_get: Option<PluginReadinessHttp>,
    #[serde(default)]
    initial_delay_seconds: u32,
    #[serde(default)]
    period_seconds: u32,
    #[serde(default)]
    timeout_seconds: u32,
    #[serde(default)]
    success_threshold: u32,
    #[serde(default)]
    failure_threshold: u32,
    /// Whatever this struct does not name — see `provider::Unconsumed`.
    #[serde(flatten)]
    rest: super::Unconsumed,
}

#[derive(serde::Deserialize)]
struct PluginReadinessExec {
    command: String,
    /// Whatever this struct does not name — see `provider::Unconsumed`.
    #[serde(flatten)]
    rest: super::Unconsumed,
}

#[derive(serde::Deserialize)]
struct PluginReadinessHttp {
    #[serde(default = "localhost")]
    host: String,
    port: u16,
    #[serde(default = "root_path")]
    path: String,
    #[serde(default = "http_scheme")]
    scheme: String,
    /// Whatever this struct does not name — see `provider::Unconsumed`.
    #[serde(flatten)]
    rest: super::Unconsumed,
}

fn localhost() -> String {
    "127.0.0.1".to_string()
}
fn root_path() -> String {
    "/".to_string()
}
fn http_scheme() -> String {
    "http".to_string()
}

fn translate_plugin_process(
    plugin: &str,
    name: &str,
    process: PluginProcess,
) -> Result<super::ServiceDecl, ProviderError> {
    // Named with the plugin as well as the process: a user did not write
    // `nginx-access`, so "the field `x` on process `nginx-access`" leaves
    // them hunting for where it came from (design.md decision 3).
    let refuse = |field: &str, why: &str| {
        ProviderError::ResolutionFailed(format!(
            "devbox plugin `{plugin}` declares `{field}` on service `{name}`, which devcroft              cannot carry: {why}. devcroft refuses rather than starting a service that differs              from what the plugin declared"
        ))
    };

    // Before anything is translated: a key no field below names is one
    // this function would otherwise drop without a word.
    let readiness = process.readiness_probe.as_ref();
    let unconsumed = [
        ("", Some(&process.rest)),
        ("shutdown", process.shutdown.as_ref().map(|s| &s.rest)),
        (
            "availability",
            process.availability.as_ref().map(|a| &a.rest),
        ),
        ("readiness_probe", readiness.map(|r| &r.rest)),
        (
            "readiness_probe.exec",
            readiness.and_then(|r| r.exec.as_ref()).map(|e| &e.rest),
        ),
        (
            "readiness_probe.http_get",
            readiness.and_then(|r| r.http_get.as_ref()).map(|h| &h.rest),
        ),
    ];
    for (prefix, rest) in unconsumed {
        if let Some(field) = rest.and_then(|r| super::first_declared_unconsumed(prefix, r)) {
            return Err(refuse(
                &field,
                "it is not among the process-compose fields devcroft reads, so devcroft has \
                 no reading of it",
            ));
        }
    }

    if !process.depends_on.is_empty() {
        return Err(refuse(
            "depends_on",
            "ordering between plugin-declared services is not translated, and devcroft will              not start them in an order the plugin did not ask for",
        ));
    }

    let mut vars = BTreeMap::new();
    for entry in &process.environment {
        let Some((key, value)) = entry.split_once('=') else {
            return Err(refuse(
                "environment",
                &format!("the entry {entry:?} is not `KEY=value`"),
            ));
        };
        vars.insert(key.to_string(), value.to_string());
    }

    let restart = match process
        .availability
        .as_ref()
        .and_then(|a| a.restart.as_deref())
    {
        None | Some("no") | Some("never") => super::RestartPolicy::Never,
        Some("on_failure") => super::RestartPolicy::OnFailure {
            max: availability_max(&process.availability),
        },
        Some("always") => super::RestartPolicy::Always {
            max: availability_max(&process.availability),
        },
        Some(other) => {
            return Err(refuse(
                "availability.restart",
                &format!("`{other}` is not a restart policy devcroft can express"),
            ));
        }
    };

    let shutdown = match &process.shutdown {
        None => super::Shutdown::Default,
        Some(PluginShutdown {
            command: Some(cmd), ..
        }) => super::Shutdown::Command(cmd.clone()),
        Some(PluginShutdown {
            signal: Some(signal),
            timeout,
            ..
        }) => super::Shutdown::Signal {
            signal: *signal,
            grace: timeout.unwrap_or(0),
        },
        Some(_) => super::Shutdown::Default,
    };

    let readiness = match process.readiness_probe {
        None => None,
        Some(probe) => {
            let kind = match (probe.exec, probe.http_get) {
                (Some(_), Some(_)) => {
                    return Err(refuse(
                        "readiness_probe",
                        "it declares both an exec and an HTTP probe, and a service is ready by                          one means",
                    ));
                }
                (Some(exec), None) => super::Probe::Command(exec.command),
                (None, Some(http)) => super::Probe::Http {
                    host: http.host,
                    port: http.port,
                    path: http.path,
                    scheme: http.scheme,
                },
                (None, None) => {
                    return Err(refuse(
                        "readiness_probe",
                        "it sets probe timing but declares neither `exec` nor `http_get`, so                          there is nothing to test",
                    ));
                }
            };
            Some(super::Readiness {
                probe: kind,
                initial_delay: probe.initial_delay_seconds,
                period: probe.period_seconds,
                probe_timeout: probe.timeout_seconds,
                success_threshold: probe.success_threshold,
                failure_threshold: probe.failure_threshold,
            })
        }
    };

    Ok(super::ServiceDecl {
        // The plugin's own process name, not a devcroft-invented one:
        // it is what a devbox user sees in devbox's tooling, and
        // renaming would make the two disagree.
        name: name.to_string(),
        command: process.command,
        vars,
        is_daemon: process.is_daemon,
        working_dir: process.working_dir,
        depends_on: Vec::new(),
        restart,
        shutdown,
        readiness,
    })
}

fn availability_max(availability: &Option<PluginAvailability>) -> u32 {
    availability
        .as_ref()
        .and_then(|a| a.max_restarts)
        .unwrap_or(0)
}

/// `up` fails at layer `provider` with the `devbox init` hint (spec:
/// "Missing environment, not missing feature") rather than letting devbox
/// itself produce a less specific error about a project it cannot find.
fn ensure_project_present(project_root: &Path) -> Result<(), ProviderError> {
    if project_root.join("devbox.json").is_file() {
        Ok(())
    } else {
        Err(ProviderError::NoEnvironment {
            provider: "devbox",
            hint: "devbox init",
        })
    }
}

/// devbox is a frontend over Nix and cannot materialize anything without
/// it (design.md decision 4). Reported by naming `nix` itself as the
/// missing binary — not `devbox`, which is already known to be present at
/// this point — so the message reads as "you also need nix", never as
/// "switch providers".
///
/// **Probes the capability rather than the binary's presence.** An
/// earlier version checked only `PATH`, which this repo has already been
/// bitten by once: `doctor`'s nix check used to probe with `nix flake
/// --help`, which succeeds even when the experimental features are off,
/// and so reported a healthy nix on a host where resolution then failed
/// (README, add-nix-provider). A `nix` that cannot evaluate is exactly
/// the failure this precondition exists to convert into a precise,
/// early error, and a presence check reports it as success.
///
/// `nix eval --expr 1` is the same probe `nix.rs`'s own provider path
/// settled on, chosen for the same reason: it requires `nix-command`,
/// which is what resolution actually fails on.
fn ensure_nix_usable() -> Result<(), ProviderError> {
    let nix = resolve_on_path("nix").ok_or(ProviderError::MissingBinary {
        provider: "nix",
        hint: "devcroft doctor",
    })?;

    let usable = Command::new(&nix)
        .arg("eval")
        .arg("--expr")
        .arg("1")
        .output()
        .is_ok_and(|o| o.status.success());

    if usable {
        Ok(())
    } else {
        Err(ProviderError::ResolutionFailed(
            "devbox requires a usable Nix, but `nix eval` failed on this host; devbox is a \
             frontend over Nix and cannot resolve packages without it (see `devcroft doctor`)"
                .to_string(),
        ))
    }
}

/// The lock key devbox would record for a declared package, replicating
/// devbox's own normalization (design.md decision 1b, measured against
/// devbox 0.18.0): a string value (array form, or an object value that is
/// itself a plain string) becomes `"{name}@{value}"`; a value with no
/// version at all (array form with no `@`, or an object value that is a
/// table with no `version` field) locks under the bare name — devbox's
/// "legacy" form, still accepted with a deprecation warning.
fn package_key(name: &str, value: &serde_json::Value) -> String {
    let version = match value {
        serde_json::Value::String(v) => Some(v.as_str()),
        serde_json::Value::Object(table) => table.get("version").and_then(|v| v.as_str()),
        _ => None,
    };
    match version {
        Some(v) => format!("{name}@{v}"),
        None => name.to_string(),
    }
}

/// Parses a devbox file, tolerating exactly what devbox itself tolerates.
///
/// `devbox.json` is **not** strict JSON. Measured against devbox 0.18.0
/// by feeding it each relaxation in turn: line comments (`//`), block
/// comments (`/* */`), and trailing commas are all accepted; hash
/// comments, single-quoted strings, and unquoted keys are rejected. That
/// is JSONC, and devbox's own documentation shows commented files, so
/// parsing strictly rejects projects devbox considers valid — found by
/// adversarial review, where `devcroft up` failed on a commented
/// `devbox.json` that `devbox list` read happily.
///
/// A ~40-line preprocessor rather than a JSONC crate: `use-nono-library`
/// established this repo weighs dependency tails seriously, and the
/// transformation is small enough to test exhaustively (strings
/// containing `//`, escaped quotes, and commas are the cases that matter,
/// and each has a test below).
fn parse_devbox_json(path: &Path) -> Result<serde_json::Value, ProviderError> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| ProviderError::ResolutionFailed(format!("reading {}: {e}", path.display())))?;
    serde_json::from_str(&strip_jsonc(&text))
        .map_err(|e| ProviderError::ResolutionFailed(format!("parsing {}: {e}", path.display())))
}

/// Removes JSONC comments and trailing commas, leaving string contents
/// untouched — a `//` or `,` inside a string literal is data, not syntax.
fn strip_jsonc(text: &str) -> String {
    let without_comments = strip_comments(text);
    strip_trailing_commas(&without_comments)
}

fn strip_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut in_string = false;
    let mut escaped = false;

    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        match c {
            '"' => {
                in_string = true;
                out.push(c);
            }
            '/' if chars.peek() == Some(&'/') => {
                for c in chars.by_ref() {
                    if c == '\n' {
                        // Keep the newline so reported error positions
                        // still line up with the file the user sees.
                        out.push('\n');
                        break;
                    }
                }
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut prev = '\0';
                for c in chars.by_ref() {
                    if prev == '*' && c == '/' {
                        break;
                    }
                    if c == '\n' {
                        out.push('\n');
                    }
                    prev = c;
                }
            }
            _ => out.push(c),
        }
    }
    out
}

fn strip_trailing_commas(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut in_string = false;
    let mut escaped = false;
    let mut i = 0;

    while i < chars.len() {
        let c = chars[i];
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if c == '"' {
            in_string = true;
            out.push(c);
            i += 1;
            continue;
        }
        if c == ',' {
            let mut j = i + 1;
            while j < chars.len() && chars[j].is_whitespace() {
                j += 1;
            }
            if matches!(chars.get(j), Some('}') | Some(']')) {
                i += 1;
                continue;
            }
        }
        out.push(c);
        i += 1;
    }
    out
}

/// The lock keys `devbox.json`'s `packages` field declares, in whichever
/// of the two accepted shapes it uses — array of `"name@version"` strings,
/// or an object map of `name` to a version string or a table. An
/// unrecognized shape fails closed (`ResolutionFailed`) rather than being
/// treated as "no packages declared": a false negative here would defeat
/// the precondition entirely, the same bias `flox.rs`'s
/// `declares_activation_hook` already uses for the same reason.
fn declared_package_keys(project_root: &Path) -> Result<Vec<String>, ProviderError> {
    let devbox_json_path = project_root.join("devbox.json");
    let parsed = parse_devbox_json(&devbox_json_path)?;

    let Some(packages) = parsed.get("packages") else {
        return Ok(Vec::new());
    };

    match packages {
        serde_json::Value::Array(items) => items
            .iter()
            .map(|v| {
                v.as_str().map(str::to_string).ok_or_else(|| {
                    ProviderError::ResolutionFailed(format!(
                        "{}'s `packages` array has a non-string entry",
                        devbox_json_path.display()
                    ))
                })
            })
            .collect(),
        serde_json::Value::Object(map) => Ok(map
            .iter()
            .map(|(name, value)| package_key(name, value))
            .collect()),
        _ => Err(ProviderError::ResolutionFailed(format!(
            "{}'s `packages` field is neither a list nor a table",
            devbox_json_path.display()
        ))),
    }
}

/// The lockfile's raw bytes, or `None` when it does not exist — both are
/// meaningful states to compare against after capture (a lockfile devbox
/// *creates* during capture is as much a resolution as one it edits).
fn read_lock(project_root: &Path) -> Option<Vec<u8>> {
    std::fs::read(project_root.join("devbox.lock")).ok()
}

/// Enforces the spec sentence [`ensure_everything_locked`] can only
/// approximate: "Resolution SHALL respect the project's lockfile and
/// SHALL NOT update it, resolve package versions, or contact a package
/// index to decide *what* to install."
///
/// **Why a post-check is needed at all**, found by adversarial review of
/// the shipped implementation rather than during design: a project whose
/// every *declared* package is locked can still have capture rewrite
/// `devbox.lock`, because devbox's lockfile also carries its own base
/// nixpkgs entry, which is not a declared package and which
/// [`ensure_everything_locked`] therefore never looks at. Measured: a
/// lockfile holding a fully-resolved `cowsay@latest` but no
/// `github:NixOS/nixpkgs/…` entry passed every precondition, and `up`
/// then resolved that entry live — against the floating
/// `nixpkgs-unstable` branch — and wrote it to disk.
///
/// **Why this is a post-check rather than one more precondition.** The
/// base entry's key is not a constant: measured, a project pinning
/// `nixpkgs.commit` in `devbox.json` locks under
/// `github:NixOS/nixpkgs/<that commit>` instead of
/// `github:NixOS/nixpkgs/nixpkgs-unstable`. Predicting the full key set
/// means reimplementing devbox's own resolution rules, which is exactly
/// what design.md decision 1 rejects ("devcroft would own a second
/// implementation of devbox's semantics, which will drift"). Comparing
/// the file's bytes needs no such knowledge and keeps working if devbox
/// changes its key scheme.
///
/// Restores the original bytes before failing, so a rejected `up` leaves
/// the working tree exactly as it found it rather than reporting a
/// violation it already committed.
fn restore_lock_if_capture_resolved(
    project_root: &Path,
    before: &Option<Vec<u8>>,
) -> Result<(), ProviderError> {
    let after = read_lock(project_root);
    if &after == before {
        return Ok(());
    }

    let lock_path = project_root.join("devbox.lock");
    match before {
        Some(bytes) => std::fs::write(&lock_path, bytes),
        // Capture created a lockfile where the project had none.
        None => std::fs::remove_file(&lock_path),
    }
    .map_err(|e| {
        ProviderError::ResolutionFailed(format!(
            "devbox resolved during `up` and rewrote {}, and restoring it failed: {e}",
            lock_path.display()
        ))
    })?;

    Err(ProviderError::ResolutionFailed(format!(
        "devbox resolved packages while capturing the environment and rewrote {} \
         (devcroft restored it); provisioning must not resolve versions or contact a \
         package index — run `devbox install` and commit the result",
        lock_path.display()
    )))
}

/// Preconditions SHALL be expressed as "nothing resolves at `up`", not as
/// "a lockfile exists" (spec, design.md decision 1b): a project declaring
/// no packages needs no lockfile at all, and — corrected by measurement,
/// superseding an earlier draft that required per-system lock coverage —
/// a lock entry present for any system resolves correctly for every
/// system from its pinned commit reference.
///
/// This is a **necessary but not sufficient** check, and deliberately so:
/// it names the offending package precisely, before anything runs, which
/// a byte comparison cannot do. What it cannot see is devbox's own base
/// nixpkgs entry, so [`restore_lock_if_capture_resolved`] backstops it
/// after capture — see that function for the measurement.
fn ensure_everything_locked(project_root: &Path) -> Result<(), ProviderError> {
    let declared = declared_package_keys(project_root)?;
    if declared.is_empty() {
        return Ok(());
    }

    let lock_path = project_root.join("devbox.lock");
    if !lock_path.is_file() {
        return Err(ProviderError::MissingLock {
            provider: "devbox",
            hint: "devbox install",
        });
    }

    // Same tolerant parse as `devbox.json`. `devbox.lock` is generated
    // rather than hand-authored, so comments in it are unlikely — but
    // reading the two files by different rules would be a surprise
    // waiting to happen, and costs nothing to avoid.
    let parsed = parse_devbox_json(&lock_path)?;
    let locked: BTreeSet<&str> = parsed
        .get("packages")
        .and_then(|v| v.as_object())
        .map(|m| m.keys().map(String::as_str).collect())
        .unwrap_or_default();

    for key in &declared {
        if !locked.contains(key.as_str()) {
            return Err(ProviderError::ResolutionFailed(format!(
                "package `{key}` is declared in devbox.json but has no resolution in \
                 devbox.lock; run `devbox install`"
            )));
        }
    }
    Ok(())
}

/// Reads devbox's activated environment by evaluating `shellenv --pure`
/// in a controlled shell and dumping the result — never by running a
/// command inside the activated shell (`devbox run`), which executes
/// `shell.init_hook` (design.md decisions 1–2).
///
/// `--pure` is mandatory, not a refinement: without it, `shellenv`
/// re-exports the invoking shell's entire ambient environment into its
/// output — measured to carry operator-specific variables that would
/// silently break the "activation diff is independent of who ran `up`"
/// guarantee every provider shares.
///
/// **Two steps, and that is the whole point.** `devbox` runs as its own
/// process so its exit status is *seen*; only its output is then eval'd in
/// a shell. The single-step form this replaced —
/// `sh -c 'eval "$("$1" shellenv --pure)" && env -0'` — discarded it:
/// command substitution does not propagate status, so a devbox that failed
/// produced an empty string, `eval ""` succeeded, `env -0` succeeded, and
/// the shell exited 0. The status check below was unreachable for the only
/// failure it was written to catch, and `resolve` returned `Ok` with an
/// environment holding nothing but `PWD` — an activation that materialized
/// no packages, reported as success, producing a sandbox in which none of
/// the project's tooling exists.
///
/// Found by a dead `nix-daemon` making `shellenv --pure` exit 1 on this
/// host; the two lockfile-refusal tests failed with "expected Err, got Ok"
/// and the swallowed status was why. Worth stating as a class rather than
/// an incident: `$(...)` inside a checked command hides the status of the
/// thing actually being checked.
///
/// Text still reaches the shell as **positional arguments**
/// (`sh -c '…' devcroft-devbox-capture <script>`, read back as `$1`), never
/// interpolated into the script body. This is the only provider that goes
/// through a shell at all — flox and nix build argv directly — so it is
/// the only one where a quote in what is passed could change what the
/// shell parses.
fn capture_activated_env(
    devbox_bin: &Path,
    project_root: &Path,
    base: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, ProviderError> {
    let shellenv = Command::new(devbox_bin)
        .arg("shellenv")
        .arg("--pure")
        .current_dir(project_root)
        .env_clear()
        .envs(base)
        .output()
        .map_err(|e| ProviderError::ResolutionFailed(format!("running `devbox shellenv`: {e}")))?;

    if !shellenv.status.success() {
        return Err(ProviderError::ResolutionFailed(format!(
            "`devbox shellenv --pure` exited with {}: {}",
            shellenv.status,
            String::from_utf8_lossy(&shellenv.stderr).trim()
        )));
    }

    // Not merged into the status check above: a devbox that exits 0 having
    // printed nothing is a different failure with a different cause, and
    // reporting it as "exited with 0" would be useless. Either way it must
    // not reach `Ok` — an empty script eval's cleanly and yields the base
    // environment unchanged, which is exactly the silent success this
    // function exists to prevent.
    if shellenv.stdout.iter().all(u8::is_ascii_whitespace) {
        return Err(ProviderError::ResolutionFailed(
            "`devbox shellenv --pure` succeeded but printed no environment; devcroft cannot \
             tell an empty activation from a broken one, so it refuses rather than building a \
             sandbox with none of the project's tooling in it"
                .to_string(),
        ));
    }

    let output = Command::new("sh")
        .arg("-c")
        .arg(r#"eval "$1" && env -0"#)
        // `$0` for the shell's own error messages, then `$1`.
        .arg("devcroft-devbox-capture")
        .arg(std::ffi::OsStr::from_bytes(&shellenv.stdout))
        .current_dir(project_root)
        .env_clear()
        .envs(base)
        .output()
        .map_err(|e| {
            ProviderError::ResolutionFailed(format!("evaluating `devbox shellenv` output: {e}"))
        })?;

    if !output.status.success() {
        return Err(ProviderError::ResolutionFailed(format!(
            "evaluating `devbox shellenv --pure` output exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }

    Ok(capture::parse_env_dump(&output.stdout))
}

/// [`devbox_fingerprint`], after the check native `up` makes first: every
/// declared package is locked. For a resolution that runs elsewhere, such as in
/// a VM-mode preparation VM.
pub fn locked_fingerprint(project_root: &Path) -> Result<String, ProviderError> {
    ensure_project_present(project_root)?;
    ensure_everything_locked(project_root)?;
    devbox_fingerprint(project_root)
}

/// Whether `devbox.json` declares a `shell.init_hook` that holds commands.
pub fn declares_init_hook(project_root: &Path) -> Result<bool, ProviderError> {
    let parsed = parse_devbox_json(&project_root.join("devbox.json"))?;
    Ok(match parsed.pointer("/shell/init_hook") {
        None | Some(serde_json::Value::Null) => false,
        Some(serde_json::Value::String(line)) => !line.trim().is_empty(),
        Some(serde_json::Value::Array(lines)) => lines
            .iter()
            .any(|l| l.as_str().is_none_or(|l| !l.trim().is_empty())),
        Some(_) => true,
    })
}

/// Content fingerprint of a devbox project's `devbox.json` + `devbox.lock`,
/// for staleness detection (spec: "Stale environment after devbox file
/// change"). `provider::is_stale` (dispatched by provider name) compares
/// this against the fingerprint recorded at the last `up`.
///
/// A lockfile's absence is hashed as a distinct state, not folded into
/// "empty" (spec: "A lockfile appearing is itself a change"). This was
/// open-coded here first and is now `capture::optional_file_part`, shared
/// with flox and nix — which had the same stated intent and the
/// `unwrap_or_default()` implementation that does not deliver it.
pub fn devbox_fingerprint(project_root: &Path) -> Result<String, ProviderError> {
    ensure_project_present(project_root)?;
    let json_path = project_root.join("devbox.json");
    let json = std::fs::read(&json_path).map_err(|e| {
        ProviderError::ResolutionFailed(format!("reading {}: {e}", json_path.display()))
    })?;
    let lock = capture::optional_file_part(&project_root.join("devbox.lock"));

    Ok(capture::fingerprint(&[&json, &lock]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{ServiceDecl, ServiceSupport};
    use std::fs;
    use std::path::PathBuf;

    fn tempdir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "devcroft-devbox-test-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn real_devbox() -> Option<PathBuf> {
        resolve_on_path("devbox").filter(|devbox| {
            Command::new(devbox)
                .arg("version")
                .output()
                .is_ok_and(|o| o.status.success())
        })
    }

    /// A stand-in `devbox` that behaves exactly as told, so the capture
    /// path's failure handling can be tested on a host with no devbox, no
    /// nix, and no daemon. The real binary cannot express "exit 0 having
    /// printed nothing" on demand, which is one of the two cases below.
    fn fake_devbox(root: &Path, body: &str) -> PathBuf {
        let path = root.join("fake-devbox");
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        fs::set_permissions(&path, perms).unwrap();

        // `ETXTBSY`, and it is a real race rather than a fluke: another
        // test thread can `fork` while this file is still open for
        // writing, and the child holds that descriptor until it `exec`s,
        // during which window executing this path fails. Waiting for the
        // window to close here keeps it from surfacing as a flaky failure
        // in whichever assertion happened to run first.
        for _ in 0..100 {
            match Command::new(&path).arg("--devcroft-probe").output() {
                Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                _ => break,
            }
        }
        path
    }

    /// Regression for a swallowed exit status, found because a dead
    /// `nix-daemon` made the real `shellenv --pure` exit 1 and two
    /// lockfile-refusal tests then failed with "expected Err, got Ok".
    ///
    /// The capture used to be one `sh -c 'eval "$(devbox shellenv
    /// --pure)" && env -0'`, and command substitution discards status: a
    /// failed devbox printed nothing, `eval ""` succeeded, and `resolve`
    /// returned `Ok` with an environment containing only `PWD`. `up` would
    /// then have built a sandbox with none of the project's tooling in it
    /// and called that success.
    #[test]
    fn capture_reports_a_failing_shellenv_instead_of_capturing_an_empty_env() {
        let root = tempdir("capture-shellenv-fails");
        let devbox = fake_devbox(&root, "echo 'daemon unreachable' >&2\nexit 1");
        let base = capture::canonical_base_env().unwrap();

        let err = capture_activated_env(&devbox, &root, &base).unwrap_err();
        match err {
            ProviderError::ResolutionFailed(msg) => {
                assert!(msg.contains("exited with"), "got: {msg}");
                assert!(msg.contains("daemon unreachable"), "got: {msg}");
            }
            other => panic!("expected ResolutionFailed naming the failure, got {other:?}"),
        }
    }

    /// The other half, and not reachable through the status check: a
    /// devbox that exits 0 having printed nothing eval's cleanly and
    /// yields the base environment unchanged — indistinguishable from a
    /// successful activation that happened to add no variables, and
    /// equally useless as a sandbox.
    #[test]
    fn capture_refuses_a_shellenv_that_succeeds_but_prints_no_environment() {
        let root = tempdir("capture-shellenv-empty");
        let devbox = fake_devbox(&root, "printf '  \\n'\nexit 0");
        let base = capture::canonical_base_env().unwrap();

        let err = capture_activated_env(&devbox, &root, &base).unwrap_err();
        match err {
            ProviderError::ResolutionFailed(msg) => {
                assert!(msg.contains("printed no environment"), "got: {msg}")
            }
            other => panic!("expected ResolutionFailed about an empty capture, got {other:?}"),
        }
    }

    /// And the success path still works, so the two refusals above are not
    /// passing by refusing everything.
    #[test]
    fn capture_reads_back_what_a_successful_shellenv_exports() {
        let root = tempdir("capture-shellenv-ok");
        let devbox = fake_devbox(&root, "echo 'export DEVCROFT_FAKE_MARKER=present'");
        let base = capture::canonical_base_env().unwrap();

        let env = capture_activated_env(&devbox, &root, &base).unwrap();
        assert_eq!(
            env.get("DEVCROFT_FAKE_MARKER").map(String::as_str),
            Some("present")
        );
    }

    /// Whether this host can actually *resolve* a devbox package, not
    /// merely whether the binaries exist.
    ///
    /// The guards below used to be `real_devbox().is_none() ||
    /// resolve_on_path("nix").is_none()` — two presence checks — and both
    /// pass on a host whose `nix-daemon` is down, where every one of these
    /// tests then fails on an error that is about the host rather than
    /// about devcroft. `ensure_nix_usable`'s own doc comment already names
    /// this mistake ("probes the capability rather than the binary's
    /// presence"); the tests had not followed it. `nix eval --expr 1` is
    /// not enough here — it is pure evaluation and succeeds with no store
    /// at all — so the store itself is probed, by
    /// `crate::provider::host_can_build_nix_closures`, shared with flox's own
    /// real-environment test for the same reason.
    fn devbox_can_resolve() -> Option<PathBuf> {
        let devbox = real_devbox()?;
        resolve_on_path("nix")?;
        crate::provider::host_can_build_nix_closures().then_some(devbox)
    }

    fn write_devbox_project(root: &Path, devbox_json: &str, lock: Option<&str>) {
        fs::write(root.join("devbox.json"), devbox_json).unwrap();
        if let Some(lock) = lock {
            fs::write(root.join("devbox.lock"), lock).unwrap();
        }
    }

    /// Materializes a **complete** lockfile the way a real project would.
    ///
    /// `devbox install`, specifically — not `devbox add`. Measured: `add`
    /// writes the package's own entry but *not* devbox's base nixpkgs
    /// entry, leaving a lockfile that capture would still have to
    /// complete (and therefore rewrite). `install` writes both, and a
    /// lockfile it produced survives capture byte-identically. Returns
    /// false when the environment cannot resolve at all (no network for
    /// nixpkgs), so callers skip rather than fail.
    fn devbox_install(devbox: &Path, root: &Path) -> bool {
        Command::new(devbox)
            .arg("install")
            .current_dir(root)
            .output()
            .is_ok_and(|o| o.status.success())
    }

    #[test]
    fn resolve_fails_with_no_environment_when_devbox_json_missing() {
        let root = tempdir("no-env");
        let err = DevboxProvider.resolve(&root).unwrap_err();
        assert_eq!(
            err,
            ProviderError::NoEnvironment {
                provider: "devbox",
                hint: "devbox init"
            }
        );
    }

    #[test]
    fn package_key_uses_object_value_string_as_version() {
        let value = serde_json::json!("latest");
        assert_eq!(package_key("ripgrep", &value), "ripgrep@latest");
    }

    #[test]
    fn package_key_reads_version_field_from_object_table() {
        let value = serde_json::json!({ "version": "14.1.0", "platforms": ["aarch64-linux"] });
        assert_eq!(package_key("ripgrep", &value), "ripgrep@14.1.0");
    }

    #[test]
    fn package_key_falls_back_to_bare_name_with_no_version() {
        let value = serde_json::json!({});
        assert_eq!(package_key("ripgrep", &value), "ripgrep");
    }

    /// The real `postgresql` plugin config, verbatim — every field the
    /// surveyed plugins use, in one file.
    const POSTGRES_PLUGIN: &str = r#"version: "0.5"

processes:
  postgresql:
    command: "sh -c 'exec postgres'"
    is_daemon: false
    shutdown:
      command: "pg_ctl stop -m fast"
    availability:
      restart: "always"
    readiness_probe:
      exec:
        command: "pg_isready"
"#;

    fn write_plugin(root: &Path, plugin: &str, config: &str) {
        let dir = root.join(".devbox/virtenv").join(plugin);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("process-compose.yaml"), config).unwrap();
    }

    fn services_of(root: &Path) -> Vec<ServiceDecl> {
        match capture_plugin_services(root).unwrap() {
            ServiceSupport::Declared(v) => v,
            other => panic!("devbox declares services; got {other:?}"),
        }
    }

    #[test]
    fn a_plugin_config_translates_whole() {
        let root = tempdir("plugin-translate");
        write_devbox_project(&root, r#"{"packages": ["postgresql@latest"]}"#, None);
        write_plugin(&root, "postgresql", POSTGRES_PLUGIN);

        let services = services_of(&root);
        assert_eq!(services.len(), 1);
        let pg = &services[0];
        assert_eq!(pg.name, "postgresql");
        assert_eq!(pg.command, "sh -c 'exec postgres'");
        assert!(!pg.is_daemon);
        assert_eq!(
            pg.shutdown,
            super::super::Shutdown::Command("pg_ctl stop -m fast".to_string())
        );
        assert_eq!(pg.restart, super::super::RestartPolicy::Always { max: 0 });
        assert_eq!(
            pg.readiness.as_ref().map(|r| r.probe.clone()),
            Some(super::super::Probe::Command("pg_isready".to_string())),
            "readiness is the field that would have failed postgres on day one"
        );
    }

    /// **The regression the measurement gate found.** Removing a package
    /// leaves its plugin directory and config behind, so a naive listing
    /// would keep starting a postgres the project no longer declares.
    #[test]
    fn a_plugin_whose_package_was_removed_declares_nothing() {
        let root = tempdir("plugin-stale");
        // The config is on disk, exactly as devbox leaves it...
        write_plugin(&root, "postgresql", POSTGRES_PLUGIN);
        // ...but the project no longer asks for the package.
        write_devbox_project(&root, r#"{"packages": []}"#, None);

        assert!(
            services_of(&root).is_empty(),
            "a stale plugin directory must not start a service the project removed"
        );
    }

    /// One plugin, several processes — `nginx` declares three.
    #[test]
    fn one_plugin_may_declare_several_services() {
        let root = tempdir("plugin-multi");
        write_devbox_project(&root, r#"{"packages": ["nginx@latest"]}"#, None);
        write_plugin(
            &root,
            "nginx",
            r#"version: "0.5"
processes:
  nginx:
    command: "nginx -g 'daemon off;'"
    availability:
      restart: on_failure
      max_restarts: 5
  nginx-error:
    command: "tail -f error.log"
    availability:
      restart: "always"
"#,
        );

        let services = services_of(&root);
        let names: Vec<&str> = services.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["nginx", "nginx-error"]);
        assert_eq!(
            services[0].restart,
            super::super::RestartPolicy::OnFailure { max: 5 }
        );
    }

    /// A project whose packages ship no services reports supported with
    /// none — not `Unsupported`, which is what lets a manifest asking for
    /// services fail loudly instead of starting nothing.
    #[test]
    fn no_plugin_services_is_declared_empty_not_unsupported() {
        let root = tempdir("plugin-none");
        write_devbox_project(&root, r#"{"packages": ["ripgrep@latest"]}"#, None);
        assert!(services_of(&root).is_empty());
    }

    /// design.md decision 3: the refusal names the plugin as well as the
    /// process, because the user did not write either.
    #[test]
    fn an_unsupported_plugin_field_is_refused_naming_the_plugin() {
        let root = tempdir("plugin-refuse");
        write_devbox_project(&root, r#"{"packages": ["weird@latest"]}"#, None);
        write_plugin(
            &root,
            "weird",
            r#"version: "0.5"
processes:
  one:
    command: "true"
  two:
    command: "true"
    depends_on:
      one:
        condition: process_started
"#,
        );

        let err = capture_plugin_services(&root).unwrap_err();
        let ProviderError::ResolutionFailed(msg) = err else {
            panic!("expected a provider-layer refusal, got {err:?}");
        };
        assert!(msg.contains("weird"), "must name the plugin: {msg}");
        assert!(msg.contains("two"), "must name the process: {msg}");
        assert!(msg.contains("depends_on"), "must name the field: {msg}");
    }

    fn plugin_refusal(name: &str, config: &str) -> String {
        let root = tempdir(name);
        write_devbox_project(&root, r#"{"packages": ["odd@latest"]}"#, None);
        write_plugin(&root, "odd", config);
        match capture_plugin_services(&root) {
            Err(ProviderError::ResolutionFailed(msg)) => msg,
            other => panic!("expected a provider-layer refusal, got {other:?}"),
        }
    }

    /// `fix-lossy-service-translation`: a key the reader does not name is
    /// refused by name, at every depth, rather than dropped by serde.
    /// `disabled` is the sharp case — process-compose's own field for a
    /// process that must not start, which a dropping reader would start.
    #[test]
    fn a_plugin_field_devcroft_does_not_read_is_refused_by_name() {
        for (case, config, field) in [
            (
                "plugin-unknown-top",
                "version: \"0.5\"\nprocesses:\n  p:\n    command: \"true\"\n    disabled: true\n",
                "`disabled`",
            ),
            (
                "plugin-unknown-nested",
                "processes:\n  p:\n    command: \"true\"\n    readiness_probe:\n      exec:\n        command: \"true\"\n      timeout: 5\n",
                "`readiness_probe.timeout`",
            ),
            (
                "plugin-unknown-global",
                "version: \"0.5\"\nenvironment:\n  - \"A=1\"\nprocesses:\n  p:\n    command: \"true\"\n",
                "top-level `environment`",
            ),
        ] {
            let msg = plugin_refusal(case, config);
            assert!(msg.contains("odd"), "{case}: must name the plugin: {msg}");
            assert!(msg.contains(field), "{case}: must name {field}: {msg}");
        }
    }

    /// The other half: the file-level `version` every plugin carries, and a
    /// key whose value says nothing, are not refusals.
    #[test]
    fn a_plugin_version_and_empty_keys_are_not_refused() {
        let root = tempdir("plugin-benign");
        write_devbox_project(&root, r#"{"packages": ["ok@latest"]}"#, None);
        write_plugin(
            &root,
            "ok",
            "version: \"0.5\"\nprocesses:\n  p:\n    command: \"true\"\n    disabled: false\n    description: \"\"\n",
        );
        assert_eq!(services_of(&root).len(), 1);
    }

    /// A config devcroft cannot parse fails loudly rather than yielding a
    /// partial service set — the same rule the environment capture
    /// follows.
    #[test]
    fn an_unparseable_plugin_config_fails_rather_than_yielding_nothing() {
        let root = tempdir("plugin-broken");
        write_devbox_project(&root, r#"{"packages": ["broken@latest"]}"#, None);
        write_plugin(
            &root,
            "broken",
            "processes: [this is not a mapping]
",
        );

        let err = capture_plugin_services(&root).unwrap_err();
        let ProviderError::ResolutionFailed(msg) = err else {
            panic!("expected a refusal, got {err:?}");
        };
        assert!(msg.contains("broken"), "got: {msg}");
    }

    #[test]
    fn declared_package_keys_reads_array_form_verbatim() {
        let root = tempdir("declared-array");
        write_devbox_project(&root, r#"{"packages": ["ripgrep@latest", "jq"]}"#, None);
        let keys = declared_package_keys(&root).unwrap();
        assert_eq!(keys, vec!["ripgrep@latest".to_string(), "jq".to_string()]);
    }

    #[test]
    fn declared_package_keys_reads_object_form() {
        let root = tempdir("declared-object");
        write_devbox_project(&root, r#"{"packages": {"ripgrep": "latest"}}"#, None);
        let keys = declared_package_keys(&root).unwrap();
        assert_eq!(keys, vec!["ripgrep@latest".to_string()]);
    }

    #[test]
    fn strip_jsonc_removes_line_and_block_comments() {
        let src = r#"{
  // line
  "packages": [], /* block */
  "shell": {}
}"#;
        let parsed: serde_json::Value = serde_json::from_str(&strip_jsonc(src)).unwrap();
        assert!(parsed.get("packages").is_some());
        assert!(parsed.get("shell").is_some());
    }

    #[test]
    fn strip_jsonc_removes_trailing_commas_in_objects_and_arrays() {
        let src = r#"{"packages": ["a", "b",], "shell": {"x": 1,},}"#;
        let parsed: serde_json::Value = serde_json::from_str(&strip_jsonc(src)).unwrap();
        assert_eq!(parsed["packages"].as_array().unwrap().len(), 2);
    }

    /// The case that breaks a naive implementation: `//`, `/*` and `,`
    /// inside a string literal are data, not syntax.
    #[test]
    fn strip_jsonc_leaves_string_contents_alone() {
        let src = r#"{"packages": ["https://example.com/x", "a,b", "/* not a comment */"]}"#;
        let parsed: serde_json::Value = serde_json::from_str(&strip_jsonc(src)).unwrap();
        let pkgs = parsed["packages"].as_array().unwrap();
        assert_eq!(pkgs[0], "https://example.com/x");
        assert_eq!(pkgs[1], "a,b");
        assert_eq!(pkgs[2], "/* not a comment */");
    }

    /// An escaped quote must not be read as the end of the string, or
    /// everything after it is treated as syntax.
    #[test]
    fn strip_jsonc_handles_escaped_quotes_inside_strings() {
        let src = r#"{"packages": ["say \"hi\" // now"]}"#;
        let parsed: serde_json::Value = serde_json::from_str(&strip_jsonc(src)).unwrap();
        assert_eq!(parsed["packages"][0], r#"say "hi" // now"#);
    }

    #[test]
    fn declared_package_keys_reads_a_commented_devbox_json() {
        let root = tempdir("declared-jsonc");
        write_devbox_project(
            &root,
            "{\n  // devbox's own docs show commented files\n  \"packages\": [\"ripgrep@latest\",],\n}",
            None,
        );
        assert_eq!(
            declared_package_keys(&root).unwrap(),
            vec!["ripgrep@latest".to_string()]
        );
    }

    #[test]
    fn declared_package_keys_is_empty_when_packages_field_absent() {
        let root = tempdir("declared-absent");
        write_devbox_project(&root, r#"{}"#, None);
        assert!(declared_package_keys(&root).unwrap().is_empty());
    }

    /// **Corrected by adversarial review.** An earlier version of this
    /// test asserted a zero-package project resolves with *no lockfile
    /// at all*, matching a spec scenario written on the reasoning "no
    /// packages declared, so nothing to resolve". Measurement falsified
    /// both: devbox's stdenv (gcc, coreutils, bash — visible on the
    /// captured `PATH` even here) comes from its base nixpkgs, and with
    /// no lockfile that base is the *floating* `nixpkgs-unstable`
    /// branch, resolved at `up` and written to disk. A zero-package
    /// devbox project is reproducible only once that base is pinned.
    #[test]
    fn resolve_succeeds_with_no_packages_once_the_base_is_locked() {
        let Some(devbox) = real_devbox() else { return };
        if resolve_on_path("nix").is_none() {
            return;
        }
        let root = tempdir("zero-packages-resolve");
        write_devbox_project(&root, "{}", None);
        if !devbox_install(&devbox, &root) {
            return;
        }
        let resolution = DevboxProvider.resolve(&root).unwrap();
        assert!(!resolution.ran_activation_hook);
    }

    /// The other half of the correction above: without that lockfile,
    /// `up` must refuse rather than silently pinning whatever
    /// `nixpkgs-unstable` points at today.
    #[test]
    fn resolve_refuses_a_zero_package_project_with_no_lockfile() {
        if devbox_can_resolve().is_none() {
            return;
        }
        let root = tempdir("zero-packages-unlocked");
        write_devbox_project(&root, "{}", None);

        let err = DevboxProvider.resolve(&root).unwrap_err();
        match err {
            ProviderError::ResolutionFailed(msg) => assert!(msg.contains("devbox install")),
            other => panic!("expected ResolutionFailed naming `devbox install`, got {other:?}"),
        }
        assert!(
            !root.join("devbox.lock").is_file(),
            "a refused `up` must not leave behind the lockfile capture created"
        );
    }

    /// Regression for the gap adversarial review found in the shipped
    /// implementation: every *declared* package is fully locked, so
    /// `ensure_everything_locked` passes, but devbox's own base nixpkgs
    /// entry is absent — so capture resolves it live (against the
    /// floating `nixpkgs-unstable` branch) and rewrites the user's
    /// lockfile. `up` must now refuse, and must leave the file untouched.
    #[test]
    fn resolve_refuses_and_restores_when_capture_would_rewrite_the_lockfile() {
        if devbox_can_resolve().is_none() {
            return;
        }
        let root = tempdir("lock-rewrite-refused");
        // `cowsay@latest`, fully resolved for this system, with no
        // `github:NixOS/nixpkgs/...` base entry beside it.
        let lock = r#"{
  "lockfile_version": "1",
  "packages": {
    "cowsay@latest": {
      "last_modified": "2026-08-12T11:28:58Z",
      "resolved": "github:NixOS/nixpkgs/044bfe75bfe4c7bbe043dc17b5e42ea823b84a09#cowsay",
      "source": "devbox-search",
      "version": "3.8.4"
    }
  }
}"#;
        write_devbox_project(&root, r#"{"packages": ["cowsay@latest"]}"#, Some(lock));

        let err = DevboxProvider.resolve(&root).unwrap_err();
        match err {
            ProviderError::ResolutionFailed(msg) => {
                assert!(msg.contains("devbox install"), "got: {msg}");
                assert!(msg.contains("restored"), "got: {msg}");
            }
            other => panic!("expected ResolutionFailed about a rewritten lockfile, got {other:?}"),
        }

        assert_eq!(
            std::fs::read_to_string(root.join("devbox.lock")).unwrap(),
            lock,
            "a refused `up` must leave devbox.lock byte-identical"
        );
    }

    /// The companion property: a project whose lockfile is genuinely
    /// complete resolves without the post-check firing, so the guard
    /// above cannot be satisfied by simply always failing.
    #[test]
    fn resolve_leaves_a_complete_lockfile_untouched() {
        let Some(devbox) = real_devbox() else { return };
        if resolve_on_path("nix").is_none() {
            return;
        }
        let root = tempdir("lock-untouched");
        write_devbox_project(&root, r#"{"packages": ["cowsay@latest"]}"#, None);
        let install = Command::new(&devbox)
            .arg("install")
            .current_dir(&root)
            .output()
            .unwrap();
        if !install.status.success() {
            return;
        }

        let before = std::fs::read(root.join("devbox.lock")).unwrap();
        DevboxProvider.resolve(&root).unwrap();
        let after = std::fs::read(root.join("devbox.lock")).unwrap();

        assert_eq!(
            before, after,
            "a complete lockfile must survive `up` unchanged"
        );
    }

    #[test]
    fn ensure_everything_locked_fails_when_lockfile_missing_entirely() {
        let root = tempdir("locked-no-lockfile");
        write_devbox_project(&root, r#"{"packages": ["ripgrep@latest"]}"#, None);
        let err = ensure_everything_locked(&root).unwrap_err();
        assert_eq!(
            err,
            ProviderError::MissingLock {
                provider: "devbox",
                hint: "devbox install"
            }
        );
    }

    #[test]
    fn ensure_everything_locked_fails_when_declared_package_has_no_lock_entry() {
        let root = tempdir("locked-partial");
        write_devbox_project(
            &root,
            r#"{"packages": ["ripgrep@latest", "jq@latest"]}"#,
            Some(r#"{"packages": {"ripgrep@latest": {"version": "15.2.0"}}}"#),
        );
        let err = ensure_everything_locked(&root).unwrap_err();
        match err {
            ProviderError::ResolutionFailed(msg) => {
                assert!(msg.contains("jq@latest"));
                assert!(msg.contains("devbox install"));
            }
            other => panic!("expected ResolutionFailed naming jq@latest, got {other:?}"),
        }
    }

    #[test]
    fn ensure_everything_locked_passes_when_lock_covers_only_a_different_system() {
        // The precondition this guards is "does a lock entry exist", not
        // "does it cover this system" (design.md decision 1b, measured:
        // an entry pinned to a different system still resolves here from
        // its fixed commit reference, without touching the lockfile).
        let root = tempdir("locked-other-system");
        write_devbox_project(
            &root,
            r#"{"packages": ["ripgrep@latest"]}"#,
            Some(
                r#"{"packages": {"ripgrep@latest": {"version": "15.2.0", "systems": {"x86_64-darwin": {}}}}}"#,
            ),
        );
        assert!(ensure_everything_locked(&root).is_ok());
    }

    #[test]
    fn ensure_everything_locked_passes_with_no_declared_packages_and_no_lockfile() {
        let root = tempdir("locked-nothing-declared");
        write_devbox_project(&root, "{}", None);
        assert!(ensure_everything_locked(&root).is_ok());
    }

    #[test]
    fn an_init_hook_is_declared_only_when_it_holds_a_command() {
        let root = tempdir("declares-init-hook");
        for (json, declared) in [
            ("{}", false),
            (r#"{"shell": {"init_hook": []}}"#, false),
            (r#"{"shell": {"init_hook": ["", " "]}}"#, false),
            (r#"{"shell": {"init_hook": "export A=1"}}"#, true),
            (r#"{"shell": {"init_hook": ["", "export A=1"]}}"#, true),
        ] {
            write_devbox_project(&root, json, None);
            assert_eq!(declares_init_hook(&root).unwrap(), declared, "{json}");
        }
    }

    #[test]
    fn devbox_fingerprint_distinguishes_absent_from_present_empty_lock() {
        let absent = tempdir("fingerprint-absent-lock");
        write_devbox_project(&absent, r#"{"packages": []}"#, None);
        let present_empty = tempdir("fingerprint-present-empty-lock");
        write_devbox_project(&present_empty, r#"{"packages": []}"#, Some(""));

        assert_ne!(
            devbox_fingerprint(&absent).unwrap(),
            devbox_fingerprint(&present_empty).unwrap()
        );
    }

    #[test]
    fn devbox_fingerprint_changes_when_a_lockfile_appears() {
        let root = tempdir("fingerprint-lock-appears");
        write_devbox_project(&root, r#"{"packages": ["ripgrep@latest"]}"#, None);
        let before = devbox_fingerprint(&root).unwrap();

        write_devbox_project(
            &root,
            r#"{"packages": ["ripgrep@latest"]}"#,
            Some(r#"{"packages": {"ripgrep@latest": {}}}"#),
        );
        let after = devbox_fingerprint(&root).unwrap();

        assert_ne!(before, after);
    }

    #[test]
    fn devbox_fingerprint_changes_when_devbox_json_changes() {
        let root = tempdir("fingerprint-json-changes");
        write_devbox_project(&root, r#"{"packages": []}"#, None);
        let before = devbox_fingerprint(&root).unwrap();

        write_devbox_project(&root, r#"{"packages": ["jq@latest"]}"#, None);
        let after = devbox_fingerprint(&root).unwrap();

        assert_ne!(before, after);
    }

    #[test]
    fn devbox_fingerprint_is_stable_for_unchanged_content() {
        let root = tempdir("fingerprint-stable");
        write_devbox_project(
            &root,
            r#"{"packages": ["ripgrep@latest"]}"#,
            Some(r#"{"packages": {"ripgrep@latest": {}}}"#),
        );
        let first = devbox_fingerprint(&root).unwrap();
        let second = devbox_fingerprint(&root).unwrap();
        assert_eq!(first, second);
    }

    #[test]
    fn devbox_fingerprint_fails_without_devbox_json() {
        let root = tempdir("fingerprint-missing");
        let err = devbox_fingerprint(&root).unwrap_err();
        assert_eq!(
            err,
            ProviderError::NoEnvironment {
                provider: "devbox",
                hint: "devbox init"
            }
        );
    }

    /// The property that qualified devbox in the first place (design.md
    /// decision 2): capture must never run `shell.init_hook`. Asserted
    /// live so a future switch back to `devbox run` for any reason would
    /// break this test rather than silently reintroducing the violation.
    #[test]
    fn devbox_shellenv_does_not_run_the_init_hook() {
        let Some(devbox) = real_devbox() else { return };
        if resolve_on_path("nix").is_none() {
            return;
        }
        let root = tempdir("init-hook-does-not-run");
        let sentinel = root.join("hook-ran");
        write_devbox_project(
            &root,
            &format!(
                r#"{{"packages": [], "shell": {{"init_hook": ["touch {}"]}}}}"#,
                sentinel.display()
            ),
            None,
        );
        if !devbox_install(&devbox, &root) {
            return;
        }

        let resolution = DevboxProvider.resolve(&root).unwrap();

        assert!(!resolution.ran_activation_hook);
        assert!(
            !sentinel.exists(),
            "init_hook ran during resolution; sentinel file was created"
        );
    }

    /// Non-stdenv marker package (design.md decision 1a): if grant
    /// derivation were narrower than the whole `/nix/store` root, this is
    /// the package whose absence from a scraped grant would be
    /// observable — ripgrep is not part of devbox's own stdenv wrapper.
    #[test]
    fn resolve_against_a_real_project_grants_the_store_root() {
        let Some(devbox) = real_devbox() else { return };
        if resolve_on_path("nix").is_none() {
            return;
        }
        let root = tempdir("real-resolve-grants");
        write_devbox_project(&root, r#"{"packages": ["ripgrep@latest"]}"#, None);
        // `install`, not `add` — see `devbox_install`'s own doc comment:
        // `add` leaves the base nixpkgs entry unlocked, which capture
        // would then have to write, and `resolve` now refuses that.
        if !devbox_install(&devbox, &root) {
            return;
        }

        let resolution = DevboxProvider.resolve(&root).unwrap();
        assert_eq!(resolution.read_only_grants, vec!["/nix/store".to_string()]);
    }
}
