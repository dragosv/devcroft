//! The `brew` applet and its private tools (`add-brew-package-layer`).
//!
//! Runs inside the session's boundary with the session's authority. Nothing
//! here runs host-side. The prefix comes from `HOMEBREW_PREFIX`, which `up`
//! sets for a sandbox whose prefix it granted (`brew:prefix`). The applet
//! checks the prefix's owner file before it touches anything.
//!
//! On macOS, zerobrew calls `codesign` and `sw_vers` from `PATH`. Before it
//! starts, the applet points its own process's `PATH` at a private directory,
//! `<prefix>/.zerobrew/tools`, whose links lead back to this binary. That
//! directory is never on the session's `PATH` (D4). zerobrew only logs a
//! signing failure, so after `execute` the applet checks every Mach-O itself
//! and rolls the plan back on any failure (D5).

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use super::macho;

/// The subcommands `brew` accepts (spec "A brew applet in every sandbox").
const COMMANDS: &str = "install, uninstall, list, info, --version";

/// Applet names this module dispatches, besides `brew`. Each tool name is
/// only reached through links in the private tools directory.
const TOOLS: &[&str] = &["codesign", "sw_vers"];
/// Tools zerobrew might call that devcroft doesn't provide. Each one logs and
/// fails, so a need for it shows up instead of silently reaching nothing.
/// Runtime applets linked into the private tools directory, dispatched by
/// the runtime itself: zerobrew's `set_permissions` post-install step runs
/// `chmod` from `PATH` (task 6.2: python, redis).
const RUNTIME_TOOLS: &[&str] = &["chmod"];
const STUBS: &[&str] = &["install_name_tool", "otool", "xcrun", "cc"];

/// The file recording each installed formula's runtime dependencies, which
/// zerobrew's database doesn't keep. Read by `uninstall` (D6).
const DEPS_FILE: &str = "devcroft-deps.json";
/// The applet's lock, held from planning to the last write (D6).
const LOCK_FILE: &str = "brew.lock";
/// The session variable `up` sets when the manifest has `[network] brew = false`.
pub const NETWORK_OFF_VAR: &str = "DEVCROFT_BREW_NETWORK";

/// Exit codes, per the error contract: 1 runtime, 2 usage, 3 environment.
/// Test seam (`test-support` only, tasks 5.3 and 5.4): how the private
/// `codesign` misbehaves, `fail`, `noop` or `missing`.
pub const TEST_SIGNER_VAR: &str = "DEVCROFT_TEST_BREW_SIGNER";
/// Test seam (`test-support` only, task 5.4): the formula whose
/// verification fails after `execute`, so the whole plan rolls back.
pub const TEST_FAIL_VAR: &str = "DEVCROFT_TEST_BREW_FAIL";

/// A test seam's value. Always `None` outside `test-support`, so a
/// default or release build never reads the variable.
#[cfg(feature = "test-support")]
fn seam(var: &str) -> Option<String> {
    std::env::var(var).ok()
}

#[cfg(not(feature = "test-support"))]
fn seam(_var: &str) -> Option<String> {
    None
}

const EXIT_RUNTIME: i32 = 1;
const EXIT_USAGE: i32 = 2;
const EXIT_ENV: i32 = 3;

/// Whether `base` names one of this module's applets.
pub fn is_applet(base: &str) -> bool {
    base == "brew" || TOOLS.contains(&base) || STUBS.contains(&base)
}

/// Dispatch `base` if it's one of this module's applets. Returns its exit
/// code, or `None` when `base` isn't ours.
pub fn dispatch(base: &str) -> Option<i32> {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    match base {
        "brew" => Some(brew(&args)),
        "codesign" => Some(codesign(&args)),
        "sw_vers" => Some(sw_vers()),
        name if STUBS.contains(&name) => {
            eprintln!("{name}: not provided by devcroft's brew (add-brew-package-layer)");
            log_stub_call(name, &args);
            Some(EXIT_RUNTIME)
        }
        _ => None,
    }
}

/// Name of the file, under `.zerobrew/`, where a stub records each call.
pub const STUB_LOG: &str = "stub-calls.log";

/// zerobrew captures a tool's output and may only warn on its failure, so
/// a stub's message alone can go unseen: each call is also appended to
/// [`STUB_LOG`], one line of the tool and its arguments (task 5.2).
fn log_stub_call(name: &str, args: &[OsString]) {
    use std::io::Write;
    let Ok(prefix) = session_prefix() else {
        return;
    };
    let path = crate::brew_prefix::zerobrew_root(&prefix).join(STUB_LOG);
    let line = std::iter::once(name.to_string())
        .chain(args.iter().map(|a| a.to_string_lossy().into_owned()))
        .collect::<Vec<_>>()
        .join(" ");
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(f, "{line}");
    }
}

fn brew(args: &[OsString]) -> i32 {
    let args: Vec<String> = args.iter().map(|a| a.to_string_lossy().into()).collect();
    let Some(cmd) = args.first().map(String::as_str) else {
        eprintln!("brew: missing subcommand; supported: {COMMANDS}");
        return EXIT_USAGE;
    };
    if cmd == "--version" {
        println!(
            "brew (devcroft runtime {}, zerobrew {})",
            env!("CARGO_PKG_VERSION"),
            ZEROBREW_REV
        );
        return 0;
    }
    if !matches!(cmd, "install" | "uninstall" | "list" | "info") {
        eprintln!("brew: unsupported subcommand `{cmd}`; supported: {COMMANDS}");
        return EXIT_USAGE;
    }
    if !cfg!(target_os = "macos") {
        eprintln!(
            "brew: not qualified on Linux yet (add-brew-package-layer group 7: the \
             Linux prefix and glibc floor are undecided)"
        );
        return EXIT_ENV;
    }
    let prefix = match session_prefix() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("brew: {e}");
            return EXIT_ENV;
        }
    };
    let rest = &args[1..];
    match cmd {
        "install" => install(&prefix, rest),
        "uninstall" => uninstall(&prefix, rest),
        "list" => list(&prefix),
        "info" => info(&prefix, rest),
        _ => unreachable!(),
    }
}

/// The zerobrew revision `Cargo.toml` pins.
const ZEROBREW_REV: &str = "52094783";

/// `HOMEBREW_PREFIX`, checked: a directory under `/opt/zb` whose owner file
/// exists. The session could change the variable, but only its own
/// `brew:prefix` grant is writable, so a wrong value fails at the kernel.
fn session_prefix() -> Result<PathBuf, String> {
    let Some(prefix) = std::env::var_os("HOMEBREW_PREFIX").map(PathBuf::from) else {
        return Err(format!(
            "this sandbox has no brew prefix (HOMEBREW_PREFIX is unset); create {} \
             on the host once (`sudo mkdir {0} && sudo chown $USER {0}`) and run \
             `devcroft up --recreate`",
            crate::brew_prefix::ROOT
        ));
    };
    if !crate::brew_prefix::is_sandbox_prefix(&prefix) {
        return Err(format!(
            "{} is not a devcroft brew prefix",
            prefix.display()
        ));
    }
    Ok(prefix)
}

/// The applet's exclusive lock on `prefix`, held while the returned file
/// lives.
fn lock(prefix: &Path) -> Result<std::fs::File, String> {
    use std::os::fd::AsRawFd;
    let dir = crate::brew_prefix::zerobrew_root(prefix);
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let path = dir.join(LOCK_FILE);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    // SAFETY: a valid open descriptor; flock only reads it.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(format!(
            "{}: {}",
            path.display(),
            std::io::Error::last_os_error()
        ));
    }
    Ok(file)
}

/// The session's `PATH`, as the applet received it, before
/// [`private_tools`] replaced it. A post-install initializer the applet
/// runs itself (`init_data_dir`) gets this one: it runs the formula's own
/// scripts, which need the session's tools, never the signer (D4).
static SESSION_PATH: std::sync::OnceLock<Option<OsString>> = std::sync::OnceLock::new();

/// Point this process's `PATH` at the private tools directory. Called once,
/// before any thread starts.
fn private_tools(prefix: &Path) -> Result<(), String> {
    SESSION_PATH.get_or_init(|| std::env::var_os("PATH"));
    let dir = crate::brew_prefix::zerobrew_root(prefix).join("tools");
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let missing_signer = seam(TEST_SIGNER_VAR).as_deref() == Some("missing");
    for name in TOOLS.iter().chain(RUNTIME_TOOLS).chain(STUBS) {
        let link = dir.join(name);
        if missing_signer && *name == "codesign" {
            let _ = std::fs::remove_file(&link);
            continue;
        }
        if std::fs::read_link(&link).ok().as_deref() != Some(exe.as_path()) {
            let _ = std::fs::remove_file(&link);
            std::os::unix::fs::symlink(&exe, &link)
                .map_err(|e| format!("{}: {e}", link.display()))?;
        }
    }
    // SAFETY: single-threaded here; the tokio runtime starts afterwards.
    unsafe { std::env::set_var("PATH", &dir) };
    Ok(())
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime")
}

fn installer(prefix: &Path) -> Result<zb_io::Installer, String> {
    zb_io::create_installer(&crate::brew_prefix::zerobrew_root(prefix), prefix, 8)
        .map_err(|e| e.to_string())
}

fn installed_names(inst: &zb_io::Installer) -> Result<BTreeMap<String, String>, String> {
    Ok(inst
        .list_installed()
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|k| (k.name, k.version))
        .collect())
}

fn read_deps(prefix: &Path) -> BTreeMap<String, Vec<String>> {
    std::fs::read(crate::brew_prefix::zerobrew_root(prefix).join(DEPS_FILE))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn write_deps(prefix: &Path, deps: &BTreeMap<String, Vec<String>>) -> Result<(), String> {
    let path = crate::brew_prefix::zerobrew_root(prefix).join(DEPS_FILE);
    let tmp = path.with_extension("json.tmp");
    let bytes = serde_json::to_vec_pretty(deps).map_err(|e| e.to_string())?;
    std::fs::write(&tmp, bytes)
        .and_then(|()| std::fs::rename(&tmp, &path))
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// Map a zerobrew error to an exit code and a message (task 4.7).
fn report_zb(e: &zb_core::Error) -> i32 {
    eprintln!("brew: {e}");
    if matches!(e, zb_core::Error::NetworkFailure { .. }) {
        network_hint();
        return EXIT_ENV;
    }
    EXIT_RUNTIME
}

/// Why brew's hosts may be unreachable, and the fix.
fn network_hint() {
    if std::env::var_os(NETWORK_OFF_VAR).is_some_and(|v| v == "off") {
        eprintln!(
            "brew: this project turned brew's network off (`[network] brew = false` in \
             devcroft.toml); remove that key to let brew reach its hosts"
        );
    } else {
        eprintln!(
            "brew: brew needs {} through the sandbox's proxy; check `devcroft why --host` \
             for each",
            crate::brew_prefix::HOSTS.join(", ")
        );
    }
}

fn install(prefix: &Path, names: &[String]) -> i32 {
    if names.is_empty() {
        eprintln!("brew install: name at least one formula");
        return EXIT_USAGE;
    }
    if let Err(e) = private_tools(prefix) {
        eprintln!("brew: {e}");
        return EXIT_ENV;
    }
    let _lock = match lock(prefix) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("brew: {e}");
            return EXIT_ENV;
        }
    };
    let rt = runtime();
    rt.block_on(install_locked(prefix, names))
}

async fn install_locked(prefix: &Path, names: &[String]) -> i32 {
    let mut inst = match installer(prefix) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("brew: {e}");
            return EXIT_ENV;
        }
    };
    let before = match installed_names(&inst) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("brew: {e}");
            return EXIT_RUNTIME;
        }
    };
    let mut plan = match inst.plan_with_options(names, false).await {
        Ok(p) => p,
        Err(e) => return report_zb(&e),
    };
    // zerobrew plans the whole closure, installed kegs included, and
    // `execute` records them again. This layer never upgrades (`upgrade`
    // exits 2), so a formula already in the prefix, at any version, stays
    // as it is. Under the lock, so a second session installing the same
    // formula sees the first's result (task 6.4).
    let already: Vec<String> = plan
        .items
        .iter()
        .filter_map(|i| {
            before
                .get(&i.install_name)
                .map(|v| format!("{} {v}", i.install_name))
        })
        .collect();
    plan.items.retain(|i| !before.contains_key(&i.install_name));
    if !already.is_empty() {
        println!("brew: already installed: {}", already.join(", "));
    }
    // Bottles only (D6): refused before any download.
    let sources: Vec<&str> = plan
        .items
        .iter()
        .filter(|i| matches!(i.method, zb_core::InstallMethod::Source(_)))
        .map(|i| i.install_name.as_str())
        .collect();
    if !sources.is_empty() {
        eprintln!(
            "brew: no bottle for this platform, and source builds are refused: {}",
            sources.join(", ")
        );
        return EXIT_RUNTIME;
    }
    if plan.items.is_empty() {
        return 0;
    }
    // `ca-certificates`' post-install needs `/usr/bin/security`; devcroft
    // writes its own trust bundle instead (D5).
    let mut ca_certificates = false;
    // `glibc`'s `configure_glibc_runtime` is a step zerobrew doesn't
    // implement; the applet runs it after `execute` (D5). The formula's
    // other steps (`ld.so.conf`, `ldconfig`) stay with zerobrew.
    let mut glibc: Vec<(String, String, bool)> = Vec::new();
    // `init_data_dir` (database servers) is another step zerobrew doesn't
    // implement; the applet runs it after the install succeeds, and its
    // failure never rolls the install back (D5).
    let mut data_dirs: Vec<(String, String, DataDir)> = Vec::new();
    for item in &mut plan.items {
        if item.formula.name == "ca-certificates" {
            item.formula.post_install_steps.clear();
            ca_certificates = true;
        }
        let version = item.formula.effective_version();
        let steps = &mut item.formula.post_install_steps;
        let before = steps.len();
        steps.retain(|s| s.action.kind() != GLIBC_STEP);
        if steps.len() != before {
            glibc.push((
                item.install_name.clone(),
                version.clone(),
                item.formula.name != "glibc",
            ));
        }
        let before = steps.len();
        steps.retain(|s| s.action.kind() != DATA_DIR_STEP);
        if steps.len() != before {
            data_dirs.push((
                item.install_name.clone(),
                version,
                DataDir::for_formula(&item.formula.name),
            ));
        }
    }
    let planned: Vec<Planned> = plan
        .items
        .iter()
        .map(|i| Planned {
            name: i.install_name.clone(),
            version: i.formula.effective_version(),
            deps: i.formula.runtime_dependencies(),
            store_key: match &i.method {
                zb_core::InstallMethod::Bottle(b) => Some(b.sha256.clone()),
                _ => None,
            },
        })
        .collect();

    let mut network = false;
    let failure = match inst.execute(plan, true).await {
        Err(e) => {
            network = matches!(e, zb_core::Error::NetworkFailure { .. });
            Some(format!("{e}"))
        }
        Ok(res) if !res.post_install_failures.is_empty() => Some(
            res.post_install_failures
                .iter()
                .map(|e| format!("post-install failed: {e}"))
                .collect::<Vec<_>>()
                .join("; "),
        ),
        Ok(_) => None,
    };
    let failure = failure
        .or_else(|| verify(&inst, &planned).err())
        .or_else(|| {
            ca_certificates
                .then(|| write_trust_bundle(prefix).err())
                .flatten()
        })
        .or_else(|| {
            glibc.iter().find_map(|(name, version, legacy)| {
                configure_glibc_runtime(prefix, &inst.keg_path(name, version), *legacy).err()
            })
        });
    if let Some(why) = failure {
        rollback(&mut inst, prefix, &before, &planned);
        eprintln!("brew: install failed and was rolled back: {why}");
        if network {
            network_hint();
            return EXIT_ENV;
        }
        return EXIT_RUNTIME;
    }
    let mut deps = read_deps(prefix);
    for p in &planned {
        deps.insert(p.name.clone(), p.deps.clone());
    }
    if let Err(e) = write_deps(prefix, &deps) {
        eprintln!("brew: {e}");
        return EXIT_RUNTIME;
    }
    for p in &planned {
        println!("brew: installed {} {}", p.name, p.version);
    }
    for (name, version, data_dir) in &data_dirs {
        let keg = inst.keg_path(name, version);
        if let Some(why) = data_dir.blocked() {
            eprintln!(
                "brew: warning: {name}: {DATA_DIR_STEP} was not run: {why}; {name} stays installed with no data directory"
            );
            continue;
        }
        if let Err(why) = data_dir.initialize(prefix, &keg) {
            let command = data_dir.command(prefix, &keg);
            let remedy = if command.is_empty() {
                String::new()
            } else {
                format!(", run `{}` to create one", command.join(" "))
            };
            eprintln!(
                "brew: warning: {name}: {DATA_DIR_STEP}: {why}; {name} stays installed with no data directory{remedy}"
            );
        }
    }
    0
}

/// The post-install step that initializes a database server's data
/// directory.
const DATA_DIR_STEP: &str = "init_data_dir";

/// Which initializer `init_data_dir` runs, and where. zerobrew keeps only
/// the type of a step it doesn't support, not its `using` and `path`, so the
/// applet maps the formula to them. Every `init_data_dir` step in the formula
/// API has one of these three shapes (measured 2026-12-12, 21 formulae):
/// `postgresql*` initializes `var/<formula>` with `initdb`; `mysql*` and
/// `percona-server*` initialize `var/mysql` with `mysqld --initialize-insecure`;
/// `mariadb*` initializes `var/mysql` with `mysql_install_db`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum DataDir {
    Postgresql {
        dir: String,
    },
    MysqlInitialize,
    MariadbInstallDb,
    /// A formula outside the measured shapes: nothing is run, and the
    /// warning says so.
    Unknown {
        formula: String,
    },
}

impl DataDir {
    fn for_formula(formula: &str) -> Self {
        if formula.starts_with("postgresql") {
            Self::Postgresql {
                dir: formula.to_owned(),
            }
        } else if formula.starts_with("mysql") || formula.starts_with("percona-server") {
            Self::MysqlInitialize
        } else if formula.starts_with("mariadb") {
            Self::MariadbInstallDb
        } else {
            Self::Unknown {
                formula: formula.to_owned(),
            }
        }
    }

    /// Why the initializer must not run on this host, if it must not.
    /// PostgreSQL needs a System V shared memory segment, which a macOS
    /// sandbox denies (`docs/known-gaps.md`): measured 2026-12-13 with
    /// postgresql@17 17.12 on macOS 15.8.3, `initdb` failed at `shmget` and
    /// left a 56-byte segment behind. macOS allows 32 of them system-wide
    /// (`kern.sysv.shmmni`), so running it on every install would in the
    /// end break PostgreSQL on the host as well.
    fn blocked(&self) -> Option<&'static str> {
        (cfg!(target_os = "macos") && matches!(self, Self::Postgresql { .. })).then_some(
            "PostgreSQL needs System V shared memory, which a macOS sandbox denies (docs/known-gaps.md)",
        )
    }

    /// The data directory, under the prefix's `var`.
    fn path(&self, prefix: &Path) -> PathBuf {
        let var = prefix.join("var");
        match self {
            Self::Postgresql { dir } => var.join(dir),
            Self::MysqlInitialize | Self::MariadbInstallDb => var.join("mysql"),
            Self::Unknown { formula } => var.join(formula),
        }
    }

    /// The file whose presence means the directory is already initialized,
    /// as Homebrew checks it.
    fn marker(&self) -> Option<&'static str> {
        match self {
            Self::Postgresql { .. } => Some("PG_VERSION"),
            Self::MysqlInitialize => Some("mysql/general_log.CSM"),
            Self::MariadbInstallDb => Some("mysql/user.frm"),
            Self::Unknown { .. } => None,
        }
    }

    /// The command Homebrew runs, with these changes (D5):
    /// - the scratch directory is the sandbox's `TMPDIR`, never the host's
    ///   `/tmp`;
    /// - no `--user`: a sandbox never runs as root, where the flag would
    ///   matter, and `mysql_install_db` turns it into a `chown` that the
    ///   runtime doesn't have;
    /// - on macOS, `mysql_install_db` gets `--force`: its `resolveip` can't
    ///   look up the host name in a sandbox (`docs/known-gaps.md`), and with
    ///   `--force` it initializes (measured 2026-12-13, mariadb 13.1.2,
    ///   macOS 15.8.3).
    fn command(&self, prefix: &Path, keg: &Path) -> Vec<String> {
        let bin = keg.join("bin");
        let data = self.path(prefix).to_string_lossy().into_owned();
        let tmp = std::env::temp_dir().to_string_lossy().into_owned();
        let basedir = format!("--basedir={}", keg.display());
        let mysql = |tool: &str, first: &str| {
            let mut c = vec![
                bin.join(tool).to_string_lossy().into_owned(),
                first.to_owned(),
            ];
            c.extend([
                basedir.clone(),
                format!("--datadir={data}"),
                format!("--tmpdir={tmp}"),
            ]);
            c
        };
        match self {
            Self::Postgresql { .. } => vec![
                bin.join("initdb").to_string_lossy().into_owned(),
                format!("--locale={GLIBC_REQUIRED_LOCALE}"),
                "-E".to_owned(),
                "UTF-8".to_owned(),
                data,
            ],
            Self::MysqlInitialize => mysql("mysqld", "--initialize-insecure"),
            Self::MariadbInstallDb => {
                let mut c = mysql("mysql_install_db", "--verbose");
                if cfg!(target_os = "macos") {
                    c.insert(1, "--force".to_owned());
                }
                c
            }
            Self::Unknown { .. } => Vec::new(),
        }
    }

    /// Create and initialize the data directory unless it already is, and
    /// say whether this call initialized it. On failure, a directory this
    /// call created is removed, so a later manual initialization starts
    /// from an empty one.
    fn initialize(&self, prefix: &Path, keg: &Path) -> Result<bool, String> {
        let Some(marker) = self.marker() else {
            let Self::Unknown { formula } = self else {
                unreachable!()
            };
            return Err(format!(
                "no known initializer for {formula}; see its caveats (`brew info {formula}`)"
            ));
        };
        let path = self.path(prefix);
        if path.join(marker).exists() {
            return Ok(false);
        }
        let created = std::fs::symlink_metadata(&path).is_err();
        std::fs::create_dir_all(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let argv = self.command(prefix, keg);
        let mut command = std::process::Command::new(&argv[0]);
        command.args(&argv[1..]).stdin(std::process::Stdio::null());
        match SESSION_PATH.get() {
            Some(Some(path)) => command.env("PATH", path),
            Some(None) => command.env_remove("PATH"),
            None => &mut command,
        };
        let result = command.output();
        let why = match result {
            Ok(out) if out.status.success() => return Ok(true),
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr);
                let lines: Vec<&str> = stderr.lines().filter(|l| !l.trim().is_empty()).collect();
                let tail = lines[lines.len().saturating_sub(3)..].join(" | ");
                format!("{} exited with {}: {tail}", argv[0], out.status)
            }
            Err(e) => format!("{}: {e}", argv[0]),
        };
        if created {
            let _ = crate::brew_prefix::remove(&path);
        }
        Err(why)
    }
}

/// Every Mach-O in the plan's kegs must carry a signature whose code-slot
/// hashes match its content (D5). Never executes anything.
fn verify(inst: &zb_io::Installer, planned: &[Planned]) -> Result<(), String> {
    let inject = seam(TEST_FAIL_VAR);
    for Planned { name, .. } in planned {
        if inject.as_deref() == Some(name.as_str()) {
            return Err(format!("{name}: failure injected by {TEST_FAIL_VAR}"));
        }
    }
    if !cfg!(target_os = "macos") {
        return Ok(());
    }
    for Planned { name, .. } in planned {
        let Some(keg) = inst.get_installed(name) else {
            return Err(format!("{name} is not recorded after install"));
        };
        let dir = inst.keg_path(name, &keg.version);
        for file in walk(&dir) {
            if let Err(why) = macho::verify_file(&file) {
                return Err(format!("{}: {why}", file.display()));
            }
        }
    }
    Ok(())
}

/// One keg of an install plan, as the applet keeps it after `execute`
/// consumes the plan.
struct Planned {
    name: String,
    version: String,
    deps: Vec<String>,
    /// The bottle's sha256, which is zerobrew's store key.
    store_key: Option<String>,
}

/// Remove every keg the plan installed: links, records and directories,
/// and the plan's store entries. zerobrew relocates and signs a bottle once,
/// when it publishes the store entry, and a retry clones that entry as is:
/// an entry left behind by a failed signer would fail every later install
/// of the formula (task 5.4). The downloaded blobs stay; they're checked
/// against their sha256 on reuse.
fn rollback(
    inst: &mut zb_io::Installer,
    prefix: &Path,
    before: &BTreeMap<String, String>,
    planned: &[Planned],
) {
    for Planned { name, version, .. } in planned.iter().rev() {
        if before.contains_key(name) {
            continue;
        }
        if inst.get_installed(name).is_some() {
            if let Err(e) = inst.uninstall(name) {
                eprintln!("brew: rollback of {name}: {e}");
            }
        } else {
            // Extracted but never recorded: remove the directory alone.
            let keg = inst.keg_path(name, version);
            let _ = crate::brew_prefix::remove(&keg);
        }
    }
    if let Err(e) = inst.gc() {
        eprintln!("brew: rollback: {e}");
    }
    // `gc` sees only recorded entries; one published before `execute`
    // failed was never recorded.
    let store = crate::brew_prefix::zerobrew_root(prefix).join("store");
    for p in planned {
        if before.contains_key(&p.name) {
            continue;
        }
        let Some(key) = p.store_key.as_deref() else {
            continue;
        };
        // A sha256 is 64 hex digits; anything else never names a path.
        if key.len() != 64 || !key.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let entry = store.join(key);
        if std::fs::symlink_metadata(&entry).is_ok()
            && let Err(e) = crate::brew_prefix::remove(&entry)
        {
            eprintln!("brew: rollback of {}: {}: {e}", p.name, entry.display());
        }
    }
}

/// Write devcroft's trust bundle where `ca-certificates`' post-install
/// would have written the system's (D5).
fn write_trust_bundle(prefix: &Path) -> Result<(), String> {
    let source = std::env::var_os("SSL_CERT_FILE")
        .map(PathBuf::from)
        .ok_or("ca-certificates: SSL_CERT_FILE is unset, so there's no trust bundle to write")?;
    let bundle = std::fs::read(&source).map_err(|e| format!("{}: {e}", source.display()))?;
    let dir = prefix.join("etc/ca-certificates");
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let target = dir.join("cert.pem");
    let _ = std::fs::remove_file(&target);
    std::fs::write(&target, bundle).map_err(|e| format!("{}: {e}", target.display()))
}

/// The post-install step of `glibc` (and its versioned formulae) that the
/// applet runs itself.
const GLIBC_STEP: &str = "configure_glibc_runtime";

/// The locales `configure_glibc_runtime` compiles, as Homebrew's
/// `install_steps/formula_actions.rb` chooses them: the values of `LANG`
/// and every `LC_*` (and `HOMEBREW_LANG` for `glibc` itself), never `C`
/// (nor `C.*` for a versioned formula), plus `en_US.UTF-8`, sorted and
/// deduplicated.
fn glibc_locales<I: IntoIterator<Item = (String, String)>>(env: I, legacy: bool) -> Vec<String> {
    let mut out: BTreeSet<String> = env
        .into_iter()
        .filter(|(key, _)| {
            key == "LANG" || key.starts_with("LC_") || (!legacy && key == "HOMEBREW_LANG")
        })
        .map(|(_, value)| value)
        .filter(|v| !v.is_empty() && v != "C" && !(legacy && v.starts_with("C.")))
        .collect();
    out.insert(GLIBC_REQUIRED_LOCALE.to_owned());
    out.into_iter().collect()
}

/// The one locale Homebrew always compiles. Failing it fails the install;
/// a locale taken from the environment that `localedef` refuses is a
/// warning instead, since the session's environment was captured from the
/// host and may name a locale this glibc doesn't define (D5).
const GLIBC_REQUIRED_LOCALE: &str = "en_US.UTF-8";

/// `localedef`'s arguments for `locale`, as Homebrew builds them: `-i
/// <lang> [-f <charmap>] <locale>`, with `utf8` spelled `UTF-8`.
fn localedef_args(locale: &str) -> Option<Vec<String>> {
    let (lang, charmap) = match locale.split_once('.') {
        Some((lang, charmap)) => (lang, Some(charmap)),
        None => (locale, None),
    };
    if lang.is_empty() {
        return None;
    }
    let mut args = vec!["-i".to_owned(), lang.to_owned()];
    if let Some(charmap) = charmap.filter(|c| !c.is_empty()) {
        let charmap = if charmap == "utf8" { "UTF-8" } else { charmap };
        args.extend(["-f".to_owned(), charmap.to_owned()]);
    }
    args.push(locale.to_owned());
    Some(args)
}

/// Homebrew's `configure_glibc_runtime` (`install_steps/formula_actions.rb`):
/// create the keg's `lib/locale`, compile the locales with the keg's own
/// `localedef`, and link `<prefix>/etc/localtime` and the keg's
/// `share/zoneinfo` to the system's when those exist and the links don't.
/// Everything it runs and writes is inside the sandbox's prefix.
fn configure_glibc_runtime(prefix: &Path, keg: &Path, legacy: bool) -> Result<(), String> {
    let locale_dir = keg.join("lib/locale");
    std::fs::create_dir_all(&locale_dir)
        .map_err(|e| format!("{GLIBC_STEP}: {}: {e}", locale_dir.display()))?;
    let localedef = keg.join("bin/localedef");
    for locale in glibc_locales(std::env::vars(), legacy) {
        let Some(args) = localedef_args(&locale) else {
            continue;
        };
        let status = std::process::Command::new(&localedef)
            .args(&args)
            .stdout(std::process::Stdio::null())
            .status();
        let failed = match status {
            Ok(s) if s.success() => continue,
            Ok(s) => format!("{} {}: {s}", localedef.display(), args.join(" ")),
            Err(e) => format!("{}: {e}", localedef.display()),
        };
        if locale == GLIBC_REQUIRED_LOCALE {
            return Err(format!("{GLIBC_STEP}: {failed}"));
        }
        eprintln!(
            "brew: warning: {GLIBC_STEP}: locale {locale} from the environment was not compiled ({failed}); programs fall back to {GLIBC_REQUIRED_LOCALE} or C"
        );
    }
    for (source, target) in [
        (Path::new("/etc/localtime"), prefix.join("etc/localtime")),
        (Path::new("/usr/share/zoneinfo"), keg.join("share/zoneinfo")),
    ] {
        if source.exists() && std::fs::symlink_metadata(&target).is_err() {
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("{GLIBC_STEP}: {}: {e}", parent.display()))?;
            }
            std::os::unix::fs::symlink(source, &target)
                .map_err(|e| format!("{GLIBC_STEP}: {}: {e}", target.display()))?;
        }
    }
    Ok(())
}

fn uninstall(prefix: &Path, names: &[String]) -> i32 {
    if names.is_empty() {
        eprintln!("brew uninstall: name at least one formula");
        return EXIT_USAGE;
    }
    let _lock = match lock(prefix) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("brew: {e}");
            return EXIT_ENV;
        }
    };
    let mut inst = match installer(prefix) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("brew: {e}");
            return EXIT_ENV;
        }
    };
    let installed = match installed_names(&inst) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("brew: {e}");
            return EXIT_RUNTIME;
        }
    };
    let mut deps = read_deps(prefix);
    let targets: BTreeSet<&str> = names.iter().map(String::as_str).collect();
    for name in &targets {
        if !installed.contains_key(*name) {
            eprintln!("brew: {name} is not installed");
            return EXIT_RUNTIME;
        }
        let dependents = dependents_of(name, &installed, &deps, &targets);
        if !dependents.is_empty() {
            eprintln!(
                "brew: {name} is needed by {}; uninstall those first",
                dependents.join(", ")
            );
            return EXIT_RUNTIME;
        }
    }
    for name in &targets {
        if let Err(e) = inst.uninstall(name) {
            eprintln!("brew: {e}");
            return EXIT_RUNTIME;
        }
        deps.remove(*name);
        println!("brew: uninstalled {name}");
    }
    if let Err(e) = write_deps(prefix, &deps) {
        eprintln!("brew: {e}");
        return EXIT_RUNTIME;
    }
    0
}

/// Installed formulae, outside `targets`, whose recorded runtime
/// dependencies include `name`.
fn dependents_of(
    name: &str,
    installed: &BTreeMap<String, String>,
    deps: &BTreeMap<String, Vec<String>>,
    targets: &BTreeSet<&str>,
) -> Vec<String> {
    deps.iter()
        .filter(|(k, d)| {
            installed.contains_key(*k)
                && !targets.contains(k.as_str())
                && d.iter().any(|x| x == name)
        })
        .map(|(k, _)| k.clone())
        .collect()
}

fn list(prefix: &Path) -> i32 {
    let inst = match installer(prefix) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("brew: {e}");
            return EXIT_ENV;
        }
    };
    match installed_names(&inst) {
        Ok(all) => {
            for (name, version) in all {
                println!("{name} {version}");
            }
            0
        }
        Err(e) => {
            eprintln!("brew: {e}");
            EXIT_RUNTIME
        }
    }
}

fn info(prefix: &Path, names: &[String]) -> i32 {
    let [name] = names else {
        eprintln!("brew info: name one formula");
        return EXIT_USAGE;
    };
    let inst = match installer(prefix) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("brew: {e}");
            return EXIT_ENV;
        }
    };
    let Some(keg) = inst.get_installed(name) else {
        eprintln!("brew: {name} is not installed");
        return EXIT_RUNTIME;
    };
    let deps = read_deps(prefix);
    println!("{} {}", keg.name, keg.version);
    println!("keg: {}", inst.keg_path(name, &keg.version).display());
    let d = deps.get(name).cloned().unwrap_or_default();
    println!(
        "depends on: {}",
        if d.is_empty() {
            "nothing".into()
        } else {
            d.join(", ")
        }
    );
    println!("personal layer: not restored by `devcroft up --recreate`");
    0
}

/// The private `codesign`: `codesign --sign - --force [--preserve-metadata=…]
/// FILE…`, as zerobrew calls it. Every file is re-hashed in place; any
/// refusal fails the call, naming the file (D4).
fn codesign(args: &[OsString]) -> i32 {
    match seam(TEST_SIGNER_VAR).as_deref() {
        Some("fail") => {
            eprintln!("codesign: failing on purpose ({TEST_SIGNER_VAR}=fail)");
            return EXIT_RUNTIME;
        }
        Some("noop") => return 0,
        _ => {}
    }
    let files: Vec<PathBuf> = args
        .iter()
        .filter(|a| {
            let s = a.to_string_lossy();
            !s.starts_with('-')
        })
        .map(PathBuf::from)
        .collect();
    let mut failed = false;
    for f in &files {
        if let Err(e) = macho::resign(f) {
            eprintln!("codesign: {}: {e}", f.display());
            failed = true;
        }
    }
    if failed { EXIT_RUNTIME } else { 0 }
}

/// The private `sw_vers`: `-productVersion` from `kern.osproductversion`.
fn sw_vers() -> i32 {
    #[cfg(target_os = "macos")]
    {
        let mut buf = [0u8; 64];
        let mut len = buf.len();
        // SAFETY: a NUL-terminated name, and buf/len describe a writable
        // buffer; no new value is set.
        let rc = unsafe {
            libc::sysctlbyname(
                c"kern.osproductversion".as_ptr(),
                buf.as_mut_ptr().cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 {
            return EXIT_RUNTIME;
        }
        println!(
            "{}",
            String::from_utf8_lossy(&buf[..len]).trim_end_matches('\0')
        );
        0
    }
    #[cfg(not(target_os = "macos"))]
    {
        EXIT_RUNTIME
    }
}

/// Regular files under `dir`, never following a link.
fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let Ok(t) = e.file_type() else { continue };
            if t.is_dir() {
                stack.push(e.path());
            } else if t.is_file() {
                out.push(e.path());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn data_dir_follows_the_measured_shapes() {
        let prefix = Path::new("/opt/zb/x");
        let keg = Path::new("/opt/zb/x/Cellar/p/1");
        let pg = DataDir::for_formula("postgresql@17");
        assert_eq!(pg.path(prefix), Path::new("/opt/zb/x/var/postgresql@17"));
        assert_eq!(pg.marker(), Some("PG_VERSION"));
        assert_eq!(
            pg.command(prefix, keg),
            [
                "/opt/zb/x/Cellar/p/1/bin/initdb",
                "--locale=en_US.UTF-8",
                "-E",
                "UTF-8",
                "/opt/zb/x/var/postgresql@17"
            ]
        );
        for (formula, tool, first, marker) in [
            (
                "mysql@8.4",
                "mysqld",
                "--initialize-insecure",
                "mysql/general_log.CSM",
            ),
            (
                "percona-server",
                "mysqld",
                "--initialize-insecure",
                "mysql/general_log.CSM",
            ),
            (
                "mariadb@11.4",
                "mysql_install_db",
                "--verbose",
                "mysql/user.frm",
            ),
        ] {
            let d = DataDir::for_formula(formula);
            assert_eq!(
                d.path(prefix),
                Path::new("/opt/zb/x/var/mysql"),
                "{formula}"
            );
            assert_eq!(d.marker(), Some(marker), "{formula}");
            let c = d.command(prefix, keg);
            assert_eq!(
                c[0],
                format!("/opt/zb/x/Cellar/p/1/bin/{tool}"),
                "{formula}"
            );
            assert!(c.contains(&first.to_owned()), "{c:?}");
            assert!(!c.iter().any(|a| a.starts_with("--user")), "{c:?}");
            assert_eq!(
                c.contains(&"--force".to_owned()),
                tool == "mysql_install_db" && cfg!(target_os = "macos"),
                "{c:?}"
            );
            assert!(
                c.contains(&"--datadir=/opt/zb/x/var/mysql".to_owned()),
                "{c:?}"
            );
            assert!(
                c.contains(&"--basedir=/opt/zb/x/Cellar/p/1".to_owned()),
                "{c:?}"
            );
            // Never the host's /tmp: the sandbox's own scratch.
            let tmp = format!("--tmpdir={}", std::env::temp_dir().display());
            assert!(c.contains(&tmp), "{c:?}");
        }
        assert!(
            DataDir::for_formula("redis")
                .command(prefix, keg)
                .is_empty()
        );
        assert_eq!(
            pg.blocked().is_some(),
            cfg!(target_os = "macos"),
            "PostgreSQL's initializer runs only off macOS"
        );
        assert!(DataDir::for_formula("mysql").blocked().is_none());
    }

    #[test]
    fn a_failed_data_dir_initializer_removes_the_directory_it_created() {
        let dir = std::env::temp_dir().join(format!("devcroft-datadir-{}", std::process::id()));
        let keg = dir.join("keg");
        let pg = DataDir::for_formula("postgresql@17");
        // No `bin/initdb` in this keg.
        let err = pg.initialize(&dir, &keg).unwrap_err();
        assert!(err.contains("initdb"), "{err}");
        assert!(!pg.path(&dir).exists());
        // Already initialized: nothing runs.
        std::fs::create_dir_all(pg.path(&dir)).unwrap();
        std::fs::write(pg.path(&dir).join("PG_VERSION"), "17\n").unwrap();
        assert!(!pg.initialize(&dir, &keg).unwrap());
        // A directory that was there before a failure is left as it was.
        std::fs::remove_file(pg.path(&dir).join("PG_VERSION")).unwrap();
        assert!(pg.initialize(&dir, &keg).is_err());
        assert!(pg.path(&dir).is_dir());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn glibc_locales_follow_homebrew() {
        let vars = env(&[
            ("LANG", "ro_RO.UTF-8"),
            ("LC_TIME", "C"),
            ("LC_CTYPE", "C.UTF-8"),
            ("LC_ALL", "ro_RO.UTF-8"),
            ("HOMEBREW_LANG", "de_DE.UTF-8"),
            ("PATH", "/bin"),
        ]);
        assert_eq!(
            glibc_locales(vars.clone(), false),
            ["C.UTF-8", "de_DE.UTF-8", "en_US.UTF-8", "ro_RO.UTF-8"]
        );
        // A versioned glibc ignores `HOMEBREW_LANG` and every `C.*`.
        assert_eq!(glibc_locales(vars, true), ["en_US.UTF-8", "ro_RO.UTF-8"]);
        assert_eq!(glibc_locales(env(&[]), false), ["en_US.UTF-8"]);
    }

    #[test]
    fn localedef_args_follow_homebrew() {
        assert_eq!(
            localedef_args("en_US.UTF-8").unwrap(),
            ["-i", "en_US", "-f", "UTF-8", "en_US.UTF-8"]
        );
        assert_eq!(
            localedef_args("de_DE.utf8").unwrap(),
            ["-i", "de_DE", "-f", "UTF-8", "de_DE.utf8"]
        );
        assert_eq!(localedef_args("fr_FR").unwrap(), ["-i", "fr_FR", "fr_FR"]);
        assert!(localedef_args(".UTF-8").is_none());
    }

    #[test]
    fn configure_glibc_runtime_fails_without_the_required_locale() {
        let dir = std::env::temp_dir().join(format!("devcroft-glibc-{}", std::process::id()));
        let keg = dir.join("keg");
        // No `bin/localedef` in this keg: the required locale fails.
        let err = configure_glibc_runtime(&dir, &keg, false).unwrap_err();
        assert!(
            err.contains(GLIBC_STEP) && err.contains("localedef"),
            "{err}"
        );
        assert!(keg.join("lib/locale").is_dir());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dependents_ignore_targets_and_uninstalled() {
        let installed: BTreeMap<String, String> = [("jq", "1"), ("oniguruma", "6")]
            .into_iter()
            .map(|(a, b)| (a.into(), b.into()))
            .collect();
        let deps: BTreeMap<String, Vec<String>> = [
            ("jq".to_string(), vec!["oniguruma".to_string()]),
            ("gone".to_string(), vec!["oniguruma".to_string()]),
        ]
        .into_iter()
        .collect();
        let none = BTreeSet::new();
        assert_eq!(
            dependents_of("oniguruma", &installed, &deps, &none),
            vec!["jq"]
        );
        let both: BTreeSet<&str> = ["jq", "oniguruma"].into_iter().collect();
        assert!(dependents_of("oniguruma", &installed, &deps, &both).is_empty());
    }

    #[test]
    fn unsupported_subcommand_is_usage() {
        assert_eq!(brew(&[OsString::from("upgrade")]), EXIT_USAGE);
        assert_eq!(brew(&[]), EXIT_USAGE);
    }
}
