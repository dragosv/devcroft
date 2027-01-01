//! The `flox` provider (task 3.2): MVP's only implemented environment
//! provider until add-nix-provider. Activation runs once, host-side,
//! before any sandbox restriction (design.md decision 2) — this module
//! never runs inside the boundary and never activates per session. Shared
//! capture/diff/fingerprint machinery lives in `provider::capture`.

use super::capture;
use super::{Provider, ProviderError, Resolution, ServiceDecl, ServiceSupport, Shutdown};
use crate::paths::resolve_on_path;
use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

pub struct FloxProvider;

impl Provider for FloxProvider {
    /// Resolve a flox environment: verify `.flox/` exists, run `flox
    /// activate -- env -0` once to capture the post-activation environment,
    /// diff it against the same fixed base activation ran with, and derive
    /// the read-only store grants the compiled policy must carry.
    fn resolve(&self, project_root: &Path) -> Result<Resolution, ProviderError> {
        ensure_environment_present(project_root)?;

        // The hook is the whole reason this branches. Where a project
        // declares `[hook].on-activate`, materializing from the project's
        // own environment would execute it host-side, unconfined, before
        // any boundary exists — the inversion `sandbox-provisioning`
        // exists to close. Materializing from a derived hook-free copy
        // avoids that without changing what gets materialized (P2d).
        let activation_script = activation_hook_script(project_root)?;
        let materialize_from = match activation_script {
            Some(_) => derive_hook_free_env(project_root, &private_env_dir(project_root)?)?,
            None => project_root.to_path_buf(),
        };

        let baseline = capture::canonical_base_env()?;
        let mut activated = capture_activated_env(&materialize_from, &baseline)?;
        if materialize_from != project_root {
            // What activation materialized must be what the project pins,
            // where the project pins anything consistent to begin with.
            if let Some(packages) = lock_drift(project_root, &materialize_from)? {
                match stale_project_lock(project_root)? {
                    // flox re-locks a stale lock for the project itself, so
                    // the copy doing so is not drift devcroft introduced; it
                    // is the project's state, and it is said.
                    Some(why) => eprintln!(
                        "devcroft: warning: flox: this project's lock is out of date with \
                         its manifest ({why}), so the environment was locked afresh and is \
                         not pinned by the project (fallback: it runs as resolved now; \
                         `flox list` in the project pins it without running its hook)"
                    ),
                    None => {
                        return Err(ProviderError::ResolutionFailed(format!(
                            "flox re-locked devcroft's hook-free copy of this environment \
                             to packages the project's lock does not pin: {packages}. \
                             Refusing rather than run what the project did not declare"
                        )));
                    }
                }
            }
            restore_project_context(
                &mut activated,
                &materialize_from,
                &built_environments(&materialize_from)?,
                project_root,
            );
        }

        Ok(Resolution {
            env: capture::changed_env(&baseline, &activated),
            unset: capture::unset_env(&baseline, &activated),
            read_only_grants: capture::store_grants(&activated),
            services: read_service_declarations(project_root)?,
            // False now even when a hook is declared: with P2d the
            // capture above runs against a derived environment that has
            // none, so nothing project-supplied executed on the host.
            // This field means "did this resolution run project code
            // unconfined", and the honest answer is now no.
            ran_activation_hook: false,
            activation_script,
        })
    }
}

/// Point a capture from the derived hook-free copy (P2d) back at what a
/// session can reach. The copy is in devcroft's own state directory, which
/// every sandbox is denied, so no captured value may still name it:
///
/// - a path under one of its `.flox/run/` links names the environment's
///   *contents*, and becomes the store path the link resolves to. The
///   project's own `run/` may never have been built, because devcroft never
///   activates the environment that has the hook;
/// - everything else names *the project* (measured: `FLOX_ENV_PROJECT`,
///   `FLOX_ENV_CACHE`, and `_FLOX_ACTIVE_ENVIRONMENTS` inside its JSON), and
///   becomes the project's path. Left as captured, a hook resolving the
///   project root through `FLOX_ENV_PROJECT` wrote into the copy, and one
///   keeping a virtualenv under `FLOX_ENV_CACHE` (flox's documented idiom)
///   lost it at every manifest edit.
fn restore_project_context(
    env: &mut BTreeMap<String, String>,
    derived: &Path,
    built: &[(String, String)],
    project_root: &Path,
) {
    let (from, to) = (derived.to_string_lossy(), project_root.to_string_lossy());
    for value in env.values_mut() {
        for (link, store_path) in built {
            *value = value.replace(link, store_path);
        }
        *value = value.replace(&*from, &to);
    }
}

/// The derived copy's `.flox/run/` links with the store path each resolves
/// to, longest first, so a link whose name starts with another's is never
/// rewritten as the shorter one.
fn built_environments(derived: &Path) -> Result<Vec<(String, String)>, ProviderError> {
    let run = derived.join(".flox/run");
    let fail = |e: std::io::Error| {
        ProviderError::ResolutionFailed(format!("reading {}: {e}", run.display()))
    };
    let mut links = Vec::new();
    for entry in std::fs::read_dir(&run).map_err(fail)? {
        let link = entry.map_err(fail)?.path();
        let target = std::fs::canonicalize(&link).map_err(fail)?;
        links.push((
            link.to_string_lossy().into_owned(),
            target.to_string_lossy().into_owned(),
        ));
    }
    links.sort_by_key(|(link, _)| std::cmp::Reverse(link.len()));
    Ok(links)
}

/// Read `[services]` out of the flox manifest, host-side, during the
/// trusted provisioning phase.
///
/// Deliberately *only* reads declarations here — the commands themselves
/// are project code and are executed inside the sandbox after
/// restriction, by the keeper. devcroft never runs `flox services
/// start`: that would require the flox binary and its internals to be
/// executable inside the compiled profile, which is exactly what the
/// "environment resolves once, at `up`" invariant rejects for
/// per-session activation, for the same reason (the profile would have
/// to grant flox internals permanently).
///
/// `manifest.toml`'s `[services]` is flox's **documented** schema, and
/// that is why it is the dependency here rather than the
/// `service-config.yaml` flox generates for its own internal
/// process-compose invocation. That file was investigated and rejected:
/// it appears in no published flox documentation, its contents are
/// tailored to flox's own lifecycle (it carries a `flox_never_exit`
/// keep-alive), and the process-compose binary it needs belongs to
/// flox's closure rather than the environment's — zero of the
/// environment's 29 requisites, with `flox-1.14.0` as the referrer. It is
/// reachable from a sandbox today only because devcroft grants
/// `/nix/store` broadly, so consuming it would work by accident and
/// break the day those grants are tightened. See add-flox-services'
/// design.md decision 1 for the full comparison.
fn read_service_declarations(project_root: &Path) -> Result<ServiceSupport, ProviderError> {
    read_service_declarations_for(project_root, flox_system())
}

fn read_service_declarations_for(
    project_root: &Path,
    system: Option<&'static str>,
) -> Result<ServiceSupport, ProviderError> {
    // The manifest flox activates, which for a composed environment is
    // not `manifest.toml` — see `effective_manifest`.
    let parsed = effective_manifest(project_root)?;

    let Some(table) = parsed.get("services") else {
        // flox supports services; this environment declares none.
        return Ok(ServiceSupport::Declared(Vec::new()));
    };
    let Some(table) = table.as_table() else {
        return Err(ProviderError::ResolutionFailed(
            "`[services]` in the flox manifest is not a table".to_string(),
        ));
    };

    let mut declared = Vec::new();
    for (name, value) in table {
        let Some(descriptor) = value.as_table() else {
            return Err(ProviderError::ResolutionFailed(format!(
                "`services.{name}` in the flox manifest is not a service descriptor table"
            )));
        };
        refuse_unconsumed_service_keys(name, descriptor)?;

        // flox's documented `systems`: "an optional list of systems on
        // which to run this service". Carried, not refused — it is a
        // statement about *where*, which devcroft can honour exactly by
        // not declaring the service elsewhere. Dropping it (as this
        // reader did until `fix-lossy-service-translation`) started a
        // service the project had restricted to another platform.
        if let Some(systems) = descriptor.get("systems") {
            let systems = systems
                .as_array()
                .and_then(|a| {
                    a.iter()
                        .map(toml::Value::as_str)
                        .collect::<Option<Vec<_>>>()
                })
                .ok_or_else(|| {
                    ProviderError::ResolutionFailed(format!(
                        "service `{name}`: `systems` must be a list of strings"
                    ))
                })?;
            match system {
                Some(this) if !systems.contains(&this) => continue,
                Some(_) => {}
                // A host flox has no name for cannot be matched against
                // the list, and guessing either way would be the silent
                // translation this function refuses elsewhere.
                None => {
                    return Err(ProviderError::ResolutionFailed(format!(
                        "service `{name}` is restricted by `systems`, and this host's \
                         platform ({}-{}) is not one flox names, so devcroft cannot tell \
                         whether it applies",
                        std::env::consts::ARCH,
                        std::env::consts::OS
                    )));
                }
            }
        }

        // A shape flox no longer produces must fail loudly rather than
        // yielding a silently empty list — the schema-drift risk
        // design.md names.
        let command = value
            .get("command")
            .and_then(toml::Value::as_str)
            .ok_or_else(|| {
                ProviderError::ResolutionFailed(format!(
                    "service `{name}` in the flox manifest has no string `command`"
                ))
            })?;

        // `vars` is not optional decoration: flox's own documented
        // example passes a service's port through it
        // (`command = "… -p \"$PGPORT\""` with `vars.PGPORT`), so a
        // reader that drops it starts the service on the wrong port —
        // silently, since the command string still looks right.
        let mut vars = BTreeMap::new();
        if let Some(table) = value.get("vars") {
            let table = table.as_table().ok_or_else(|| {
                ProviderError::ResolutionFailed(format!("service `{name}`: `vars` is not a table"))
            })?;
            for (k, v) in table {
                // TOML allows non-strings here; process-compose
                // environment entries are strings. Reject rather than
                // stringify, so a manifest meaning `PORT = 5432` is not
                // silently reinterpreted.
                let v = v.as_str().ok_or_else(|| {
                    ProviderError::ResolutionFailed(format!(
                        "service `{name}`: var `{k}` must be a string"
                    ))
                })?;
                vars.insert(k.clone(), v.to_string());
            }
        }

        let is_daemon = match value.get("is-daemon") {
            None => false,
            Some(v) => v.as_bool().ok_or_else(|| {
                ProviderError::ResolutionFailed(format!(
                    "service `{name}`: `is-daemon` must be a boolean"
                ))
            })?,
        };

        // Nested as `shutdown.command` in the manifest.
        let shutdown_command = value
            .get("shutdown")
            .and_then(|s| s.get("command"))
            .map(|c| {
                c.as_str().map(str::to_string).ok_or_else(|| {
                    ProviderError::ResolutionFailed(format!(
                        "service `{name}`: `shutdown.command` must be a string"
                    ))
                })
            })
            .transpose()?;

        // A backgrounding service with no shutdown command cannot be
        // stopped — killing the launcher that already exited does
        // nothing. Caught here, at resolution, rather than discovered at
        // `down` when the process survives teardown.
        if is_daemon && shutdown_command.is_none() {
            return Err(ProviderError::ResolutionFailed(format!(
                "service `{name}` sets `is-daemon` but declares no \
                 `shutdown.command`; it could not be stopped at teardown"
            )));
        }

        declared.push(ServiceDecl {
            name: name.clone(),
            command: command.to_string(),
            vars,
            is_daemon,
            // flox's schema declares none of these. The defaults are
            // exactly what this produced before `ServiceDecl` grew,
            // which a byte-identical rendered config asserts rather than
            // assumes.
            working_dir: None,
            depends_on: Vec::new(),
            restart: super::RestartPolicy::Never,
            shutdown: match shutdown_command {
                Some(cmd) => Shutdown::Command(cmd),
                None => Shutdown::Default,
            },
            // flox's `[services]` schema has no readiness concept, so a
            // dependent waits for started — the only condition flox makes
            // available.
            readiness: None,
        });
    }
    // BTreeMap iteration order from toml's table is already sorted by
    // key, which keeps resolution deterministic.
    Ok(ServiceSupport::Declared(declared))
}

/// This host as flox names a system (`x86_64-linux`, `aarch64-darwin`),
/// or `None` for one flox does not support.
fn flox_system() -> Option<&'static str> {
    use std::env::consts::{ARCH, OS};
    Some(match (ARCH, OS) {
        ("x86_64", "linux") => "x86_64-linux",
        ("aarch64", "linux") => "aarch64-linux",
        ("x86_64", "macos") => "x86_64-darwin",
        ("aarch64", "macos") => "aarch64-darwin",
        _ => return None,
    })
}

/// Refuse any key in a flox service descriptor this reader does not
/// carry, naming it.
///
/// flox's parser is itself strict (measured, flox 1.14: an unknown key is
/// "unknown field `restart`, expected one of `command`, `vars`,
/// `is-daemon`, `shutdown`, `systemd`, `systems`"), so a manifest flox
/// accepts can hold only those six. That is why this is not redundant:
/// the list grows with flox, and a key a newer flox accepts is one this
/// reader would otherwise drop without a word.
fn refuse_unconsumed_service_keys(
    name: &str,
    descriptor: &toml::Table,
) -> Result<(), ProviderError> {
    let refuse = |field: &str, why: &str| {
        ProviderError::ResolutionFailed(format!(
            "flox service `{name}` declares `{field}`, which devcroft cannot carry: {why}. \
             devcroft refuses rather than starting a service that differs from what the \
             project declared"
        ))
    };
    for key in descriptor.keys() {
        match key.as_str() {
            "command" | "vars" | "is-daemon" | "systems" => {}
            "shutdown" => {
                if let Some(extra) = descriptor["shutdown"]
                    .as_table()
                    .and_then(|s| s.keys().find(|k| *k != "command"))
                {
                    return Err(refuse(
                        &format!("shutdown.{extra}"),
                        "flox's `shutdown` has only `command`, and this is a field devcroft \
                         has no reading of",
                    ));
                }
            }
            // In flox's parser but not its documentation (measured, flox
            // 1.14): a systemd unit — `unit.{requires,after,…}` and
            // `service.{restart,memory_max,…}` among others. Every part of
            // it is ordering, restart or resource policy devcroft would not
            // honour, so it is refused whole rather than read in part.
            "systemd" => {
                return Err(refuse(
                    "systemd",
                    "it describes a systemd unit (ordering, restart and resource limits), \
                     none of which devcroft's supervisor would apply",
                ));
            }
            other => {
                return Err(refuse(
                    other,
                    "it is not part of the flox service schema devcroft reads (`command`, \
                     `vars`, `is-daemon`, `shutdown.command`, `systems`)",
                ));
            }
        }
    }
    Ok(())
}

/// The manifest flox actually activates, as a TOML table.
///
/// For most environments that is `manifest.toml` itself. For a
/// **composed** one it is not: what included environments contribute —
/// hooks, services, profile scripts, packages — exists only in the merged
/// manifest flox records in `manifest.lock` (`flox list --config` prints
/// the same thing). Reading `manifest.toml` there was measured, with an
/// included environment declaring a hook and a service, to
///
/// - drop the included service: `up` counted one service of two; and
/// - **miss the included `[hook].on-activate`**, which sent the project
///   down the un-derived path, where flox ran the merged hook on the
///   host, unconfined, during `up` — a marker written outside the project
///   root proved it. That is the two-phase invariant broken, through a
///   section of the manifest nobody had looked at.
///
/// Composition is a non-empty `include.environments`, **not the presence
/// of `[include]`**: `flox init`'s stock manifest ships an empty
/// `[include]` table, so testing for the table would treat every flox
/// project as composed.
///
/// A composed environment whose lock is missing or out of date with its
/// manifest fails here rather than being read anyway: the merged manifest
/// in such a lock is not this environment's, and guessing at a hook is
/// exactly how it ran on the host. `flox list` re-locks one without
/// running any hook (measured), so that is what the error says to run.
fn effective_manifest(project_root: &Path) -> Result<toml::Table, ProviderError> {
    let env = project_root.join(".flox/env");
    let path = env.join("manifest.toml");
    // No manifest to read is not "no services declared" or "no hook" —
    // `ensure_environment_present` already established `.flox/` exists,
    // so this is an unreadable environment, not an absent one.
    let text = std::fs::read_to_string(&path)
        .map_err(|e| ProviderError::ResolutionFailed(format!("reading {}: {e}", path.display())))?;
    // `toml::Table`, not `toml::Value`: in toml 1.x parsing a whole
    // document as `Value` rejects flox's real manifest outright
    // ("unexpected content, expected nothing"), which is why
    // `config::parse` already uses `Table` for devcroft.toml. Caught by
    // the existing against-real-flox test, not by reasoning.
    let declared = text.parse::<toml::Table>().map_err(|e| {
        ProviderError::ResolutionFailed(format!(
            "parsing {}: {e}\n\
             devcroft must parse this manifest to separate materialization from \
             `[hook].on-activate`; it will not fall back to running the hook on the host",
            path.display()
        ))
    })?;
    if !is_composed(&declared) {
        return Ok(declared);
    }

    let lock_path = env.join("manifest.lock");
    let unusable = |why: String| {
        ProviderError::ResolutionFailed(format!(
            "this flox environment composes others (`include.environments`), and what they \
             contribute — hooks and services among it — exists only in the merged manifest \
             flox records in {}, which {why}. devcroft will not guess at it, since an \
             included hook it cannot see would run on the host; run `flox list` in the \
             project (it re-locks without running any hook) and retry",
            lock_path.display()
        ))
    };
    let lock_text = std::fs::read_to_string(&lock_path)
        .map_err(|e| unusable(format!("could not be read ({e})")))?;
    let lock: serde_json::Value = serde_json::from_str(&lock_text)
        .map_err(|e| unusable(format!("could not be parsed ({e})")))?;
    let composer = lock
        .pointer("/compose/composer")
        .ok_or_else(|| unusable("records no composition".to_string()))?;
    let declared_json = serde_json::to_value(&declared)
        .map_err(|e| ProviderError::ResolutionFailed(format!("reading the flox manifest: {e}")))?;
    // Compared section by section, and only the sections read from the
    // merged view: flox normalizes what it records (an absent `[options]`
    // comes back as `{}`, measured), so a whole-document comparison would
    // call every lock stale.
    for section in ["include", "hook", "profile", "services"] {
        if pruned(declared_json.get(section)) != pruned(composer.get(section)) {
            return Err(unusable(format!(
                "is out of date with `manifest.toml`'s `[{section}]`"
            )));
        }
    }
    let merged = lock
        .get("manifest")
        .ok_or_else(|| unusable("records no merged manifest".to_string()))?;
    serde_json::from_value::<toml::Table>(pruned(Some(merged))).map_err(|e| {
        unusable(format!(
            "holds a merged manifest devcroft cannot read ({e})"
        ))
    })
}

fn is_composed(manifest: &toml::Table) -> bool {
    manifest
        .get("include")
        .and_then(|i| i.get("environments"))
        .and_then(toml::Value::as_array)
        .is_some_and(|a| !a.is_empty())
}

/// `value` with nulls and empty tables removed at every depth, absent
/// becoming an empty table: the normalization under which a manifest and
/// the copy of it flox records compare equal. Also what makes the merged
/// manifest representable as TOML, which has no null.
fn pruned(value: Option<&serde_json::Value>) -> serde_json::Value {
    use serde_json::Value;
    fn prune(v: &Value) -> Option<Value> {
        match v {
            Value::Null => None,
            Value::Object(o) => {
                let kept: serde_json::Map<_, _> = o
                    .iter()
                    .filter_map(|(k, v)| prune(v).map(|v| (k.clone(), v)))
                    .collect();
                (!kept.is_empty()).then_some(Value::Object(kept))
            }
            Value::Array(a) => Some(Value::Array(a.iter().filter_map(prune).collect())),
            other => Some(other.clone()),
        }
    }
    value
        .and_then(prune)
        .unwrap_or_else(|| Value::Object(Default::default()))
}

/// `up` fails at layer `provider` with the `flox init` hint (spec: "Missing
/// environment, not missing feature") rather than letting `flox activate`
/// produce its own, less specific error.
/// Build a **derived, hook-free copy** of this project's flox environment
/// and return its directory, so materialization can run without executing
/// the project's `[hook].on-activate` (`sandbox-provisioning` P2d).
///
/// This is the workaround for a flox interface gap, and it works because
/// of one measured property: **a hook is not a package input.** Stripping
/// the `[hook]` table leaves the resolved closure byte-identical —
/// verified live, same store path, same locked package set — so this is a
/// *split* of materialization from activation, not a different
/// environment. If that ever stopped holding, this would be silently
/// materializing something the project did not declare, which is why
/// `tests/flox_derived_env.rs` asserts the closure identity rather than
/// merely that activation succeeds.
///
/// **The project's own `.flox/` is read, never written**, and the copy is
/// never kept anywhere a workload can write. flox runs whatever hook the
/// copy's manifest holds, on the host, so the copy decides what runs outside
/// the boundary. It used to live under the project's `.devcroft/`, which the
/// workload can write: a session that appended a `[hook]` to it had that hook
/// run unconfined at the next `up` (reproduced on macOS, 2027-01-01). It is
/// now under devcroft's state directory (`private_env_dir`), which is
/// baseline-denied to every sandbox, and `restore_project_context` turns what
/// activation captured into store paths, so no session needs to read it.
///
/// Keyed by the environment's fingerprint: a manifest or lock change
/// produces a different directory rather than a stale one being reused.
fn derive_hook_free_env(
    project_root: &Path,
    private: &Path,
) -> Result<std::path::PathBuf, ProviderError> {
    let derived = private.join(manifest_fingerprint(project_root)?);
    let env_dir = derived.join(".flox/env");

    // Already derived for this exact manifest+lock: reuse it. The
    // fingerprint is what makes this safe — a changed environment gets a
    // different path rather than hitting this branch. **Unless its lock has
    // drifted** from the project's (a copy derived before devcroft wrote a
    // consistent lock, which flox then re-locked): such a copy could
    // materialize packages the project does not pin, so it is derived again
    // rather than trusted.
    if env_dir.join("manifest.toml").is_file() {
        // A stale project lock makes every copy "drift"; re-deriving would
        // only repeat it, so such a copy is reused and the warning says why.
        if lock_drift(project_root, &derived)?.is_none()
            || stale_project_lock(project_root)?.is_some()
        {
            return Ok(derived);
        }
        std::fs::remove_dir_all(&derived).map_err(|e| {
            ProviderError::ResolutionFailed(format!(
                "removing the drifted copy {}: {e}",
                derived.display()
            ))
        })?;
    }

    std::fs::create_dir_all(&env_dir).map_err(|e| {
        ProviderError::ResolutionFailed(format!("creating {}: {e}", env_dir.display()))
    })?;

    let source = project_root.join(".flox");
    let manifest_text = std::fs::read_to_string(source.join("env/manifest.toml"))
        .map_err(|e| ProviderError::ResolutionFailed(format!("reading the flox manifest: {e}")))?;

    let manifest = strip_hook(&manifest_text)?;

    // The lock pins the closure, and it is copied with one edit: `hook`
    // removed from the manifest flox embeds in it, so lock and manifest
    // agree. **Copied verbatim, they did not** (the manifest had lost its
    // hook), and flox re-locked the copy on activation (measured: the
    // embedded manifest rewritten). Re-locking re-resolves, and only flox's
    // habit of keeping existing pins stood between that and materializing
    // versions the project never declared. With the two consistent, flox
    // leaves the lock untouched (measured); `lock_drift` checks after
    // activation either way.
    let lock_from = source.join("env/manifest.lock");
    if lock_from.is_file() {
        let text = std::fs::read_to_string(&lock_from).map_err(|e| {
            ProviderError::ResolutionFailed(format!("reading {}: {e}", lock_from.display()))
        })?;
        std::fs::write(env_dir.join("manifest.lock"), lock_without_hook(&text)?).map_err(|e| {
            ProviderError::ResolutionFailed(format!("writing the derived lock: {e}"))
        })?;
    }
    // `env.json` carries the environment's *name*, which flox surfaces as
    // `FLOX_ENV_DESCRIPTION`; without it the derived environment would
    // report itself under the scratch directory's name.
    let from = source.join("env.json");
    if from.is_file() {
        std::fs::copy(&from, derived.join(".flox/env.json")).map_err(|e| {
            ProviderError::ResolutionFailed(format!("copying {}: {e}", from.display()))
        })?;
    }
    // Last, because its presence is what marks a copy as complete above.
    std::fs::write(env_dir.join("manifest.toml"), manifest).map_err(|e| {
        ProviderError::ResolutionFailed(format!("writing the derived manifest: {e}"))
    })?;

    Ok(derived)
}

/// Where this project's hook-free copies live: devcroft's state directory,
/// keyed by the project root. The leading underscore keeps it from ever
/// being a sandbox's own directory, as with `_fleet`. It outlives `up`
/// because flox's `run/` links in it are what keeps the closure from being
/// garbage-collected under a running sandbox; `rm` removes it.
fn private_env_dir(project_root: &Path) -> Result<std::path::PathBuf, ProviderError> {
    use sha2::{Digest, Sha256};
    let fail = |e: std::io::Error| {
        ProviderError::ResolutionFailed(format!("locating devcroft's flox environments: {e}"))
    };
    let root = std::fs::canonicalize(project_root).map_err(fail)?;
    let key: String = Sha256::digest(root.as_os_str().as_encoded_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    Ok(crate::lifecycle::data_dir()
        .map_err(fail)?
        .join("_flox-env")
        .join(key))
}

/// Remove this project's hook-free copies. Best-effort: called once no
/// sandbox of the project remains, and a leftover copy is litter.
pub(crate) fn remove_private_envs(project_root: &Path) {
    if let Ok(dir) = private_env_dir(project_root) {
        let _ = std::fs::remove_dir_all(&dir);
        // Only while empty: other projects' copies keep the parent.
        if let Some(parent) = dir.parent() {
            let _ = std::fs::remove_dir(parent);
        }
    }
}

/// What a VM-mode preparation VM activates for its Linux guest: the project's
/// environment without its hook, as `derive_hook_free_env` writes it. Kept in
/// memory, so nothing a workload can edit sits between the two.
pub(crate) struct GuestInstall {
    pub manifest: String,
    pub lock: String,
    /// `env.json`, naming the environment as one in a directory. The lock
    /// already pins what a FloxHub one would be pulled for.
    pub pointer: String,
    pub services: Vec<String>,
    pub has_hook: bool,
}

pub(crate) fn guest_install(
    root: &Path,
    system: &'static str,
) -> Result<GuestInstall, ProviderError> {
    let read = |file: &str| {
        std::fs::read_to_string(root.join(".flox").join(file))
            .map_err(|e| ProviderError::ResolutionFailed(format!("reading .flox/{file}: {e}")))
    };
    if let Some(why) = stale_project_lock(root)? {
        return Err(ProviderError::ResolutionFailed(format!(
            "flox: this project's lock is out of date with its manifest ({why}), and VM mode \
             runs only what the lock pins; run `flox list` in the project and commit the result"
        )));
    }
    let pointer: serde_json::Value = serde_json::from_str(&read("env.json")?)
        .map_err(|e| ProviderError::ResolutionFailed(format!("parsing .flox/env.json: {e}")))?;
    let name = pointer
        .get("name")
        .and_then(|n| n.as_str())
        .ok_or_else(|| ProviderError::ResolutionFailed(".flox/env.json has no name".into()))?;
    let ServiceSupport::Declared(services) = read_service_declarations_for(root, Some(system))?
    else {
        return Err(ProviderError::ResolutionFailed(
            "flox services could not be read".into(),
        ));
    };
    Ok(GuestInstall {
        manifest: strip_hook(&read("env/manifest.toml")?)?,
        lock: lock_without_hook(&read("env/manifest.lock")?)?,
        pointer: serde_json::json!({"name": name, "version": 1}).to_string(),
        services: services.into_iter().map(|s| s.name).collect(),
        has_hook: activation_hook_script(root)?.is_some(),
    })
}

/// The project's lock, with `hook` removed from the manifest flox embeds in
/// it, so it agrees with the derived manifest. Fails rather than copying an
/// unreadable lock as-is, which would be the inconsistent copy this exists
/// to prevent.
fn lock_without_hook(lock_text: &str) -> Result<String, ProviderError> {
    let mut lock: serde_json::Value = serde_json::from_str(lock_text)
        .map_err(|e| ProviderError::ResolutionFailed(format!("parsing the flox lock: {e}")))?;
    // Every manifest the lock records, not only the merged one: a composed
    // environment's lock also keeps the composing manifest and a snapshot
    // of each included one (`compose.composer`, `compose.include[].manifest`),
    // and a hook left in any of them is a hook flox could merge back in.
    // The composer must lose it regardless, to agree with the derived
    // `manifest.toml` it records — the same reason the merged one does.
    let mut manifests = vec!["/manifest".to_string(), "/compose/composer".to_string()];
    let included = lock
        .pointer("/compose/include")
        .and_then(|i| i.as_array())
        .map_or(0, Vec::len);
    manifests.extend((0..included).map(|i| format!("/compose/include/{i}/manifest")));
    for pointer in manifests {
        if let Some(manifest) = lock.pointer_mut(&pointer).and_then(|m| m.as_object_mut()) {
            manifest.remove("hook");
        }
    }
    serde_json::to_string_pretty(&lock)
        .map_err(|e| ProviderError::ResolutionFailed(format!("serialising the derived lock: {e}")))
}

/// What a lock pins, per package and system: the fields that decide what
/// gets materialized (`outputs`, `derivation`, `locked_url`). Cosmetic
/// fields flox may rewrite are left out, so a re-lock that changed nothing
/// that is built is not called drift.
fn locked_packages(
    lock_text: &str,
) -> Result<std::collections::BTreeMap<(String, String), serde_json::Value>, ProviderError> {
    let lock: serde_json::Value = serde_json::from_str(lock_text)
        .map_err(|e| ProviderError::ResolutionFailed(format!("parsing a flox lock: {e}")))?;
    let field =
        |p: &serde_json::Value, k: &str| p.get(k).and_then(|v| v.as_str()).unwrap_or("").to_owned();
    Ok(lock
        .get("packages")
        .and_then(|p| p.as_array())
        .into_iter()
        .flatten()
        .map(|p| {
            (
                (field(p, "install_id"), field(p, "system")),
                serde_json::json!({
                    "outputs": p.get("outputs"),
                    "derivation": p.get("derivation"),
                    "locked_url": p.get("locked_url"),
                }),
            )
        })
        .collect())
}

/// Why the project's own lock is out of date with its manifest, when the
/// packages its `[install]` declares are not the ones its lock holds; `None`
/// when they agree. A descriptor edited in place (a changed version) is not
/// seen, and then a re-lock shows as drift and is refused, which is the
/// conservative direction.
fn stale_project_lock(project_root: &Path) -> Result<Option<String>, ProviderError> {
    let env = project_root.join(".flox/env");
    let Ok(lock) = std::fs::read_to_string(env.join("manifest.lock")) else {
        return Ok(None);
    };
    // What flox activates: a composed environment locks its included
    // environments' packages too, which `manifest.toml` alone would call
    // "locked but no longer declared".
    let manifest = effective_manifest(project_root)?;
    let declared: std::collections::BTreeSet<String> = manifest
        .get("install")
        .and_then(|i| i.as_table())
        .map(|t| t.keys().cloned().collect())
        .unwrap_or_default();
    let locked: std::collections::BTreeSet<String> = locked_packages(&lock)?
        .into_keys()
        .map(|(id, _)| id)
        .collect();
    let unlocked: Vec<&String> = declared.difference(&locked).collect();
    let gone: Vec<&String> = locked.difference(&declared).collect();
    Ok(match (unlocked.is_empty(), gone.is_empty()) {
        (true, true) => None,
        _ => Some(
            [
                (!unlocked.is_empty()).then(|| format!("declared but not locked: {unlocked:?}")),
                (!gone.is_empty()).then(|| format!("locked but no longer declared: {gone:?}")),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join("; "),
        ),
    })
}

/// The packages the derived copy's lock pins differently from the
/// project's, named; `None` when they agree (or the project has no lock).
fn lock_drift(project_root: &Path, derived: &Path) -> Result<Option<String>, ProviderError> {
    let read = |p: &Path| std::fs::read_to_string(p.join(".flox/env/manifest.lock")).ok();
    let (Some(project), Some(copy)) = (read(project_root), read(derived)) else {
        return Ok(None);
    };
    let (want, got) = (locked_packages(&project)?, locked_packages(&copy)?);
    let differing: Vec<String> = want
        .keys()
        .chain(got.keys())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .filter(|k| want.get(*k) != got.get(*k))
        .map(|(id, system)| format!("{id} ({system})"))
        .collect();
    Ok((!differing.is_empty()).then(|| differing.join(", ")))
}

/// Remove the `[hook]` table from a flox manifest, leaving everything
/// else — `[install]`, `[vars]`, `[services]`, `[profile]` — untouched.
///
/// Operates on the parsed TOML rather than on text. A regex over the raw
/// manifest would be shorter and wrong in a way that matters here:
/// `flox init`'s stock manifest ships a commented-out `[hook]` block, and
/// a hook's body is a multi-line string that can itself contain anything,
/// including lines that look like TOML table headers. Getting this wrong
/// silently changes what gets materialized, which is the one thing this
/// function must not do.
fn strip_hook(manifest_text: &str) -> Result<String, ProviderError> {
    let mut parsed: toml::Table = manifest_text
        .parse()
        .map_err(|e| ProviderError::ResolutionFailed(format!("parsing the flox manifest: {e}")))?;
    parsed.remove("hook");
    toml::to_string(&parsed).map_err(|e| {
        ProviderError::ResolutionFailed(format!("serialising the derived manifest: {e}"))
    })
}

/// The project's `[hook].on-activate` script, read as **data**.
///
/// Never executed here. It travels out through `Resolution` so that `up`
/// can run it *inside* the sandbox after restriction — the two-phase
/// execution invariant, applied to a provider's activation code for the
/// first time.
///
/// **Fails rather than guessing on an unreadable or malformed manifest**,
/// and the direction matters. This replaced a `-> bool` predicate whose
/// documented posture was to err toward "there might be a hook", because
/// a false negative defeated the warning it fed. The same asymmetry is
/// now sharper: a false negative here would route the project down the
/// *undeived* path and execute its hook on the host — the exact thing
/// this mechanism exists to prevent. Since a manifest that cannot be
/// parsed also cannot have its `[hook]` table stripped, there is no safe
/// way to proceed, so it is an error.
///
/// Does not match on raw text. `flox init`'s stock manifest ships a
/// `[hook]` section whose `on-activate` is commented out; a substring
/// search would treat every freshly created environment as hooked.
fn activation_hook_script(project_root: &Path) -> Result<Option<String>, ProviderError> {
    // The merged manifest for a composed environment, whose hook is the
    // included ones' and this one's concatenated (measured) — reading
    // `manifest.toml` alone missed an included hook, and that hook then
    // ran on the host. See `effective_manifest`.
    let parsed = effective_manifest(project_root)?;
    Ok(parsed
        .get("hook")
        .and_then(|h| h.as_table())
        .and_then(|h| h.get("on-activate"))
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .filter(|s| !s.trim().is_empty()))
}

/// The `[profile]` scripts a flox environment declares (`common`, `bash`,
/// `zsh`, `fish`), in that order; empty when it declares none or the
/// manifest cannot be read (resolution reports an unreadable manifest).
///
/// devcroft never runs them. flox sources them only into an interactive
/// shell it starts itself, and `flox activate -- env` starts none
/// (measured: a `[profile]` script left no marker where the hook did), and
/// a devcroft session is not a flox shell. So what a profile sets (aliases,
/// prompt, shell functions) is absent from every session, and
/// `profile_warning` says so once at `up` rather than letting it go
/// missing silently.
pub fn declared_profile_scripts(project_root: &Path) -> Vec<&'static str> {
    let Ok(parsed) = effective_manifest(project_root) else {
        return Vec::new();
    };
    let Some(profile) = parsed.get("profile").and_then(|p| p.as_table()) else {
        return Vec::new();
    };
    ["common", "bash", "zsh", "fish"]
        .into_iter()
        .filter(|k| {
            profile
                .get(*k)
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.trim().is_empty())
        })
        .collect()
}

/// The one warning `up` (and `fleet up`) print for a declared `[profile]`:
/// the aspect, why, and the fallback, as every degraded capability is
/// reported. `None` when nothing is declared.
pub fn profile_warning(project_root: &Path) -> Option<String> {
    let scripts = declared_profile_scripts(project_root);
    if scripts.is_empty() {
        return None;
    }
    Some(format!(
        "flox [profile] ({}) never runs in devcroft: flox sources it only into its own \
         interactive shell, and a devcroft session is not one (fallback: variables belong \
         in [vars] and setup in [hook].on-activate, which do apply; aliases and shell \
         functions have no equivalent)",
        scripts.join(", ")
    ))
}

fn ensure_environment_present(project_root: &Path) -> Result<(), ProviderError> {
    if project_root.join(".flox").is_dir() {
        Ok(())
    } else {
        Err(ProviderError::NoEnvironment {
            provider: "flox",
            hint: "flox init",
        })
    }
}

fn capture_activated_env(
    project_root: &Path,
    base: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, ProviderError> {
    let flox_bin = resolve_on_path("flox").ok_or(ProviderError::MissingBinary {
        provider: "flox",
        hint: "devcroft doctor",
    })?;

    let output = Command::new(flox_bin)
        .arg("activate")
        .arg("--")
        .arg("env")
        .arg("-0")
        .current_dir(project_root)
        .env_clear()
        .envs(base)
        .output()
        .map_err(|e| ProviderError::ResolutionFailed(format!("running `flox activate`: {e}")))?;

    if !output.status.success() {
        return Err(ProviderError::ResolutionFailed(format!(
            "`flox activate` exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        )));
    }

    Ok(capture::parse_env_dump(&output.stdout))
}

/// The names of services this project's flox environment declares, or an
/// empty list when there is no flox environment, it declares none, or it
/// cannot be read.
///
/// Exists for one caller: `up`'s check that a project is not silently
/// dropping declared services because `env.provider` names a provider
/// with no service concept (`lifecycle::up::
/// ensure_no_services_declared_for_another_provider`). Best-effort by
/// construction — an unreadable or malformed flox manifest is *not* this
/// function's error to raise, since the project did not ask devcroft to
/// use flox at all; the honest answer there is "nothing to warn about",
/// not a failure about a provider the manifest does not name.
pub fn declared_service_names(project_root: &Path) -> Vec<String> {
    match read_service_declarations(project_root) {
        Ok(ServiceSupport::Declared(services)) => services.into_iter().map(|s| s.name).collect(),
        _ => Vec::new(),
    }
}

/// Content fingerprint of a flox environment's `manifest.toml` + lockfile,
/// for staleness detection (spec: "Stale environment after manifest
/// change"). `provider::is_stale` (dispatched by provider name) compares
/// this against the fingerprint recorded at the last `up`.
pub fn manifest_fingerprint(project_root: &Path) -> Result<String, ProviderError> {
    ensure_environment_present(project_root)?;
    let manifest_path = project_root.join(".flox/env/manifest.toml");
    let manifest = std::fs::read(&manifest_path).map_err(|e| {
        ProviderError::ResolutionFailed(format!("reading {}: {e}", manifest_path.display()))
    })?;
    // The lockfile does not exist until the first activation; its absence
    // is itself part of what makes a fingerprint change once one appears
    // — which is why this goes through `optional_file_part` rather than
    // `unwrap_or_default()`, the latter having collapsed "absent" and
    // "present but empty" into the same hash.
    let lock = capture::optional_file_part(&project_root.join(".flox/env/manifest.lock"));

    Ok(capture::fingerprint(&[&manifest, &lock]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn tempdir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("devcroft-flox-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn flox_env(root: &Path, manifest: &str, lock: Option<&str>) {
        let env_dir = root.join(".flox/env");
        fs::create_dir_all(&env_dir).unwrap();
        fs::write(env_dir.join("manifest.toml"), manifest).unwrap();
        if let Some(lock) = lock {
            fs::write(env_dir.join("manifest.lock"), lock).unwrap();
        }
    }

    const LOCK: &str = r#"{
      "manifest": {"version": 1, "install": {"jq": {}}, "hook": {"on-activate": "x"}},
      "packages": [
        {"install_id": "jq", "system": "aarch64-linux", "outputs": {"out": "/nix/store/a-jq"},
         "locked_url": "u1", "priority": 5}
      ]
    }"#;

    #[test]
    fn the_derived_lock_agrees_with_the_derived_manifest() {
        let lock: serde_json::Value =
            serde_json::from_str(&lock_without_hook(LOCK).unwrap()).unwrap();
        assert!(lock["manifest"].get("hook").is_none());
        // Nothing else moves: the pins are the project's.
        assert_eq!(lock["manifest"]["install"]["jq"], serde_json::json!({}));
        assert_eq!(
            locked_packages(&lock.to_string()).unwrap(),
            locked_packages(LOCK).unwrap()
        );
        assert!(lock_without_hook("not json").is_err());
    }

    #[test]
    fn drift_is_a_change_in_what_is_built_not_in_cosmetics() {
        let project = tempdir("drift-project");
        let copy = tempdir("drift-copy");
        flox_env(&project, "version = 1\n", Some(LOCK));
        // A cosmetic difference (priority) is not drift.
        flox_env(
            &copy,
            "version = 1\n",
            Some(&LOCK.replace("\"priority\": 5", "\"priority\": 9")),
        );
        assert_eq!(lock_drift(&project, &copy).unwrap(), None);
        // A different output is, and the package is named.
        flox_env(&copy, "version = 1\n", Some(&LOCK.replace("a-jq", "b-jq")));
        assert_eq!(
            lock_drift(&project, &copy).unwrap().as_deref(),
            Some("jq (aarch64-linux)")
        );
    }

    #[test]
    fn a_project_lock_behind_its_manifest_is_named_as_stale() {
        // What `flox init` then an edit leaves: a lock with no packages.
        let root = tempdir("stale");
        flox_env(
            &root,
            "version = 1\n[install]\njq.pkg-path = \"jq\"\n",
            Some(r#"{"manifest": {"version": 1}, "packages": []}"#),
        );
        let why = stale_project_lock(&root).unwrap().unwrap();
        assert!(
            why.contains("declared but not locked") && why.contains("jq"),
            "{why}"
        );

        // A lock that holds what the manifest declares is not stale.
        let current = tempdir("current");
        flox_env(
            &current,
            "version = 1\n[install]\njq.pkg-path = \"jq\"\n",
            Some(LOCK),
        );
        assert_eq!(stale_project_lock(&current).unwrap(), None);
    }

    #[test]
    fn declared_profile_scripts_are_named_and_empty_ones_are_not() {
        let root = tempdir("profile");
        flox_env(
            &root,
            "version = 1\n\n[profile]\ncommon = 'alias ll=ls'\nbash = ''\nfish = 'set x 1'\n",
            None,
        );
        assert_eq!(declared_profile_scripts(&root), ["common", "fish"]);
        let warning = profile_warning(&root).unwrap();
        assert!(warning.contains("(common, fish)"), "{warning}");
        assert!(warning.contains("fallback"), "{warning}");

        let none = tempdir("no-profile");
        flox_env(&none, "version = 1\n", None);
        assert!(profile_warning(&none).is_none());
    }

    #[test]
    fn project_context_names_the_project_and_the_store_never_the_copy() {
        let derived = Path::new("/state/_flox-env/k/abc");
        let run = "/state/_flox-env/k/abc/.flox/run/x-dev";
        let built = [(run.to_owned(), "/nix/store/h-environment-dev".to_owned())];
        let mut env: BTreeMap<String, String> = [
            ("FLOX_ENV_PROJECT", "/state/_flox-env/k/abc"),
            ("FLOX_ENV_CACHE", "/state/_flox-env/k/abc/.flox/cache"),
            (
                "_FLOX_ACTIVE_ENVIRONMENTS",
                r#"[{"environment":{"path":"/state/_flox-env/k/abc/.flox"}}]"#,
            ),
            ("FLOX_ENV", run),
            ("PATH", &format!("{run}/bin:/usr/bin")),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
        restore_project_context(&mut env, derived, &built, Path::new("/p"));
        assert_eq!(env["FLOX_ENV_PROJECT"], "/p");
        assert_eq!(env["FLOX_ENV_CACHE"], "/p/.flox/cache");
        assert_eq!(
            env["_FLOX_ACTIVE_ENVIRONMENTS"],
            r#"[{"environment":{"path":"/p/.flox"}}]"#
        );
        assert_eq!(env["FLOX_ENV"], "/nix/store/h-environment-dev");
        assert_eq!(env["PATH"], "/nix/store/h-environment-dev/bin:/usr/bin");
    }

    #[test]
    fn a_copy_planted_in_the_project_is_never_what_gets_activated() {
        let root = tempdir("planted").canonicalize().unwrap();
        let private = tempdir("planted-private");
        flox_env(
            &root,
            "version = 1\n\n[hook]\non-activate = 'project'\n",
            None,
        );
        let name = format!(
            "{}{}",
            super::super::DERIVED_ENV_PREFIX,
            manifest_fingerprint(&root).unwrap()
        );
        let planted = root.join(".devcroft").join(name).join(".flox/env");
        fs::create_dir_all(&planted).unwrap();
        fs::write(
            planted.join("manifest.toml"),
            "version = 1\n\n[hook]\non-activate = 'planted'\n",
        )
        .unwrap();

        let derived = derive_hook_free_env(&root, &private).unwrap();
        assert!(derived.starts_with(&private), "{}", derived.display());
        let manifest = fs::read_to_string(derived.join(".flox/env/manifest.toml")).unwrap();
        assert!(!manifest.contains("hook"), "{manifest}");
        // Production keeps copies in the state directory, not the project.
        let real = private_env_dir(&root).unwrap();
        assert!(real.starts_with(crate::lifecycle::data_dir().unwrap()));
        assert!(!real.starts_with(&root));
    }

    #[test]
    fn resolve_fails_with_no_environment_when_flox_dir_missing() {
        let root = tempdir("no-env");
        let err = FloxProvider.resolve(&root).unwrap_err();
        assert_eq!(
            err,
            ProviderError::NoEnvironment {
                provider: "flox",
                hint: "flox init"
            }
        );
    }

    #[test]
    fn manifest_fingerprint_changes_when_manifest_changes() {
        let root = tempdir("fingerprint-manifest");
        flox_env(&root, "version = 1\n", Some("locked-a"));
        let before = manifest_fingerprint(&root).unwrap();

        flox_env(&root, "version = 2\n", Some("locked-a"));
        let after = manifest_fingerprint(&root).unwrap();

        assert_ne!(before, after);
    }

    #[test]
    fn manifest_fingerprint_is_stable_for_unchanged_content() {
        let root = tempdir("fingerprint-stable");
        flox_env(&root, "version = 1\n", Some("locked-a"));

        let first = manifest_fingerprint(&root).unwrap();
        let second = manifest_fingerprint(&root).unwrap();

        assert_eq!(first, second);
    }

    #[test]
    fn manifest_fingerprint_fails_without_flox_environment() {
        let root = tempdir("fingerprint-missing");
        let err = manifest_fingerprint(&root).unwrap_err();
        assert_eq!(
            err,
            ProviderError::NoEnvironment {
                provider: "flox",
                hint: "flox init"
            }
        );
    }

    #[test]
    fn resolve_against_real_flox_environment_if_available() {
        // Best-effort integration check: only runs meaningfully where
        // `flox` is installed and a real environment can be initialized
        // (the devcontainer provides both — see task 3.2's Dockerfile
        // change). Skips quietly otherwise so the suite stays portable.
        //
        // The store probe is not redundant with the version check: `flox
        // --version` and `flox init` both succeed with the `nix-daemon`
        // down, and `resolve` — which builds the environment — then fails
        // on `Connection refused`. Guarding only on the binary reported
        // that host state as a devcroft regression.
        if Command::new("flox").arg("--version").output().is_err()
            || !crate::provider::host_can_build_nix_closures()
        {
            return;
        }
        let root = tempdir("real-resolve");
        let init = Command::new("flox")
            .arg("init")
            .current_dir(&root)
            .output()
            .unwrap();
        if !init.status.success() {
            return;
        }

        let resolution = FloxProvider.resolve(&root).unwrap();
        assert!(resolution.env.contains_key("PATH"));
        assert!(!resolution.read_only_grants.is_empty());
        // A freshly initialized flox environment declares no services,
        // but flox *supports* them — the two must stay distinguishable.
        assert_eq!(resolution.services, ServiceSupport::Declared(Vec::new()));
    }

    #[test]
    fn services_are_read_from_the_flox_manifest() {
        let root = tempdir("services-decl");
        flox_env(
            &root,
            r#"
            version = 1
            [services]
            redis.command = "redis-server --port 6379"
            db.command = "postgres -D ./pgdata"
            "#,
            None,
        );

        let ServiceSupport::Declared(services) = read_service_declarations(&root).unwrap() else {
            panic!("flox must report itself as supporting services");
        };
        // Sorted by key, so resolution stays deterministic.
        assert_eq!(services.len(), 2);
        assert_eq!(services[0].name, "db");
        assert_eq!(services[0].command, "postgres -D ./pgdata");
        assert_eq!(services[1].name, "redis");
    }

    #[test]
    fn vars_is_daemon_and_shutdown_are_all_read() {
        // The whole documented schema, not just `command`. Modeled on
        // flox's own documented example, where the port arrives through
        // `vars` — dropping it would start the service on the wrong port
        // while the command string still looked correct.
        let root = tempdir("services-full");
        flox_env(
            &root,
            r#"
            version = 1
            [services.database]
            command = "exec postgres -D \"$PGDATA\" -p \"$PGPORT\""
            vars.PGPORT = "5433"
            vars.PGDATA = "./pgdata"
            is-daemon = true
            shutdown.command = "pg_ctl stop -D ./pgdata"
            "#,
            None,
        );

        let ServiceSupport::Declared(services) = read_service_declarations(&root).unwrap() else {
            panic!("expected declared services");
        };
        assert_eq!(services.len(), 1);
        let db = &services[0];
        assert_eq!(db.vars.get("PGPORT").map(String::as_str), Some("5433"));
        assert_eq!(db.vars.get("PGDATA").map(String::as_str), Some("./pgdata"));
        assert!(db.is_daemon);
        assert_eq!(
            match &db.shutdown {
                Shutdown::Command(c) => Some(c.as_str()),
                _ => None,
            },
            Some("pg_ctl stop -D ./pgdata")
        );
    }

    #[test]
    fn a_daemon_without_a_shutdown_command_is_rejected() {
        // Such a service is unstoppable: the launcher exits immediately
        // by design, so killing it at teardown reaps nothing. Better to
        // fail at resolution than to discover it when `down` leaves a
        // database running.
        let root = tempdir("services-daemon-nostop");
        flox_env(
            &root,
            "version = 1\n[services.db]\ncommand = \"start-db\"\nis-daemon = true\n",
            None,
        );
        let err = read_service_declarations(&root).unwrap_err();
        match err {
            ProviderError::ResolutionFailed(msg) => {
                assert!(msg.contains("db") && msg.contains("shutdown"), "{msg}");
            }
            other => panic!("expected ResolutionFailed, got {other:?}"),
        }
    }

    #[test]
    fn a_non_string_var_is_rejected_rather_than_stringified() {
        // `PGPORT = 5432` (an integer) must not be silently reinterpreted
        // as the string "5432" — the manifest means something devcroft
        // cannot faithfully represent, so it says so.
        let root = tempdir("services-badvar");
        flox_env(
            &root,
            "version = 1\n[services.db]\ncommand = \"x\"\nvars.PGPORT = 5432\n",
            None,
        );
        assert!(read_service_declarations(&root).is_err());
    }

    #[test]
    fn no_services_section_is_supported_but_empty() {
        let root = tempdir("services-none");
        flox_env(&root, "version = 1\n", None);
        assert_eq!(
            read_service_declarations(&root).unwrap(),
            ServiceSupport::Declared(Vec::new()),
            "absent [services] means none declared, not unsupported"
        );
    }

    #[test]
    fn a_service_without_a_command_fails_loudly() {
        // The schema-drift guard: a shape flox no longer produces must
        // fail rather than silently resolving to an empty service list,
        // which would look exactly like "no services declared".
        let root = tempdir("services-drift");
        flox_env(
            &root,
            "version = 1\n[services]\nweird = { port = 5432 }\n",
            None,
        );
        let err = read_service_declarations(&root).unwrap_err();
        match err {
            ProviderError::ResolutionFailed(msg) => {
                assert!(msg.contains("weird"), "error must name the service: {msg}");
            }
            other => panic!("expected ResolutionFailed, got {other:?}"),
        }
    }

    fn service_refusal(name: &str, manifest: &str) -> String {
        let root = tempdir(name);
        flox_env(&root, manifest, None);
        match read_service_declarations(&root) {
            Err(ProviderError::ResolutionFailed(msg)) => msg,
            other => panic!("expected a provider-layer refusal, got {other:?}"),
        }
    }

    /// `fix-lossy-service-translation` 2.1: a key this reader does not
    /// carry is refused, naming the service and the field — at the top of
    /// the descriptor, inside `shutdown`, and for `systemd`, which flox's
    /// parser accepts but devcroft's supervisor would not honour.
    #[test]
    fn a_service_key_devcroft_does_not_carry_is_refused_by_name() {
        for (case, manifest, field) in [
            (
                "residue-top",
                "version = 1\n[services.api]\ncommand = \"x\"\nrestart = \"always\"\n",
                "`restart`",
            ),
            (
                "residue-shutdown",
                "version = 1\n[services.api]\ncommand = \"x\"\nshutdown.command = \"y\"\nshutdown.timeout = 5\n",
                "`shutdown.timeout`",
            ),
            (
                "residue-systemd",
                "version = 1\n[services.api]\ncommand = \"x\"\nsystemd.service.restart = \"always\"\n",
                "`systemd`",
            ),
        ] {
            let msg = service_refusal(case, manifest);
            assert!(
                msg.contains("`api`") && msg.contains(field),
                "{case}: must name the service and {field}: {msg}"
            );
        }
    }

    /// 2.2: every form flox documents still reads, `systems` included —
    /// the regression this change most plausibly causes.
    #[test]
    fn every_documented_service_form_still_reads() {
        let this = flox_system().expect("tests run on a host flox supports");
        let root = tempdir("services-documented");
        flox_env(
            &root,
            &format!(
                r#"
                version = 1
                [services.db]
                command = "pg_ctl start"
                vars.PGPORT = "5433"
                is-daemon = true
                shutdown.command = "pg_ctl stop"
                systems = ["{this}"]
                "#
            ),
            None,
        );
        let ServiceSupport::Declared(services) = read_service_declarations(&root).unwrap() else {
            panic!("expected declared services");
        };
        assert_eq!(services.len(), 1);
        assert_eq!(services[0].name, "db");
    }

    /// `systems` is carried, not dropped: a service restricted to another
    /// platform is not declared here. Dropping the key started it anyway.
    #[test]
    fn a_service_restricted_to_another_system_is_not_declared() {
        let other = if flox_system() == Some("x86_64-linux") {
            "aarch64-darwin"
        } else {
            "x86_64-linux"
        };
        let root = tempdir("services-systems");
        flox_env(
            &root,
            &format!(
                "version = 1\n[services.here]\ncommand = \"a\"\n\
                 [services.elsewhere]\ncommand = \"b\"\nsystems = [\"{other}\"]\n"
            ),
            None,
        );
        let ServiceSupport::Declared(services) = read_service_declarations(&root).unwrap() else {
            panic!("expected declared services");
        };
        let names: Vec<_> = services.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["here"]);
    }

    /// A composed environment's services come from the merged manifest
    /// flox records in its lock, not from `manifest.toml` alone — which
    /// was measured to drop every service an included environment adds.
    #[test]
    fn a_composed_environment_reads_services_from_the_merged_manifest() {
        let root = tempdir("services-composed");
        let manifest = "version = 1\n\
                        [include]\nenvironments = [{ dir = \"../common\" }]\n\
                        [services.own]\ncommand = \"a\"\n";
        let lock = r#"{
          "manifest": {"version": 1, "services": {
            "own": {"command": "a"},
            "included": {"command": "b"}
          }},
          "compose": {"composer": {
            "version": 1,
            "include": {"environments": [{"dir": "../common"}]},
            "services": {"own": {"command": "a"}}
          }},
          "packages": []
        }"#;
        flox_env(&root, manifest, Some(lock));
        let ServiceSupport::Declared(services) = read_service_declarations(&root).unwrap() else {
            panic!("expected declared services");
        };
        let names: Vec<_> = services.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["included", "own"]);
    }

    /// A lock whose recorded composer no longer matches the manifest is
    /// refused rather than read: its merged view is another environment's.
    #[test]
    fn a_composed_environment_with_a_stale_lock_is_refused() {
        let root = tempdir("services-composed-stale");
        let manifest = "version = 1\n\
                        [include]\nenvironments = [{ dir = \"../common\" }]\n\
                        [services.own]\ncommand = \"changed\"\n";
        let lock = r#"{
          "manifest": {"version": 1, "services": {"own": {"command": "a"}}},
          "compose": {"composer": {
            "version": 1,
            "include": {"environments": [{"dir": "../common"}]},
            "services": {"own": {"command": "a"}}
          }},
          "packages": []
        }"#;
        flox_env(&root, manifest, Some(lock));
        match read_service_declarations(&root) {
            Err(ProviderError::ResolutionFailed(msg)) => {
                assert!(
                    msg.contains("[services]") && msg.contains("flox list"),
                    "{msg}"
                );
            }
            other => panic!("expected a refusal naming the stale section, got {other:?}"),
        }
    }

    /// `flox init`'s stock manifest ships an empty `[include]`; that is not
    /// composition, and must not send every project to the lock.
    #[test]
    fn an_empty_include_table_is_not_composition() {
        let root = tempdir("services-empty-include");
        flox_env(
            &root,
            "version = 1\n[include]\n[services.api]\ncommand = \"a\"\n",
            None,
        );
        assert!(matches!(
            read_service_declarations(&root).unwrap(),
            ServiceSupport::Declared(s) if s.len() == 1
        ));
    }
}
