//! The provider-row fixture contract (`test-runtime-fixture`).
//!
//! A neutral-surface test — one that exercises devcroft's own behaviour
//! rather than a provider's — is written once against [`ProviderFixture`]
//! and runs against whichever row `DEVCROFT_TEST_PROVIDER` selects. The
//! point is that 25 of this suite's test files currently build a real flox
//! environment only to get past `up`, then assert something with no
//! provider content at all.
//!
//! **Why this lives in `tests/` and not in the crate.** It runs `flox
//! init`, `nix flake lock`, `devbox install`. That is test infrastructure,
//! and putting it behind the crate's `test-support` feature would carry
//! provider-invoking code in the library's own source for no product
//! reason. The seam the crate *does* expose (`up_with_provider`) is a
//! different thing and stays where it is.
//!
//! **Rows do not need the seam.** For flox, nix and devbox, the row writes
//! a `devcroft.toml` naming that provider and the test calls the ordinary
//! public `up`. Only a synthetic row would need `ProviderEntry` injection,
//! and that row does not exist yet — see this change's task 0, which
//! measured that `up` refuses an environment whose shell is not inside the
//! store. So the matrix over real providers works today with no feature
//! flag, which is the half worth having first.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Command;

/// What a row can and cannot exercise.
///
/// **Consulted by tests; never their row's name.** A neutral test that
/// wrote `if fx.name() == "flox"` would reintroduce the per-provider
/// conditionals this contract exists to remove, and the first such branch
/// makes every later one look normal. Ask what the row *supports*.
#[derive(Debug, Clone, Copy)]
pub struct ProviderCapabilities {
    /// Supervised services (`[services]` → process-compose). Flox only:
    /// nix and devbox have no service concept, which is a property of
    /// those providers rather than of this fixture.
    pub services: bool,
    /// The provider runs a project-supplied activation hook that devcroft
    /// has to confine (`fix-provisioning-hooks`). Flox only.
    pub activation_hook: bool,
    /// The row's environment provides ordinary external utilities —
    /// `pwd`, `sleep`, `wc` and friends — as *binaries*, not just as shell
    /// builtins.
    ///
    /// True for every real provider row, which installs coreutils. False for
    /// the Nix-free row, which supplies a POSIX shell and nothing else: a
    /// test that runs `exec -- pwd` needs a `pwd` binary on the sandbox's
    /// `PATH`, and a shell builtin does not satisfy `Command::new("pwd")`.
    ///
    /// Declared rather than papered over, because the alternative — rewriting
    /// such a test to go through `sh -c` — would change what it asserts. The
    /// point of `exec -- <cmd>` is exec'ing a command, not a shell.
    pub external_utils: bool,
    /// A sandbox on this row can be created by shelling out to the
    /// `devcroft` binary, not only through the in-process seam.
    ///
    /// False for the injected row, and this one is structural rather than a
    /// gap to close: the CLI resolves its provider from `manifest.env.provider`,
    /// and a row whose provider exists only as an in-process object has none
    /// to name. Any test that runs `devcroft up` as a subprocess needs this.
    ///
    /// Note what it does *not* block: a CLI `up` that fails before provider
    /// resolution still behaves correctly on this row — the project-root
    /// identity check is deliberately early enough to be one of those.
    pub cli_drivable: bool,
    /// `status` can tell whether this row's environment drifted.
    ///
    /// True for every row today. It was false for the injected row until
    /// `status_with_provider` existed: `up` took its provider through the
    /// seam while `status` re-derived one from `manifest.env.provider`, so a
    /// row's fingerprint was honoured going in and ignored coming out.
    ///
    /// Kept as a capability rather than deleted now that all rows have it —
    /// a future row that cannot fingerprint its own environment is exactly
    /// the case this describes, and the gate costs nothing.
    pub staleness: bool,
    /// The row's shell turns `trap '' SIG` into a real ignored disposition,
    /// so a session can be made to ignore a signal.
    ///
    /// False for the Nix-free row, measured: brush 0.4.0 records the trap
    /// (`trap -p` prints it) but never installs `SIG_IGN`, so the process
    /// still dies from the signal. Only a test that needs a session which
    /// *survives* a signal consults this; signal forwarding itself is not
    /// affected.
    pub signal_traps: bool,
    /// The row has what the boundary tests probe with: `bash` (for its
    /// `/dev/tcp`), a `cat` binary, and a shell whose failed `kill` names
    /// the errno.
    ///
    /// The errno is the point, not the tools. A boundary test has to tell a
    /// refusal by the backend (`EPERM`, `ESRCH`, `EACCES`) from a command
    /// that failed for any other reason, and a bare non-zero exit cannot.
    /// False for the Nix-free row, measured: it ships no `bash` or `cat`, and
    /// brush 0.4.0's `kill` reports only "failed to send signal to process".
    /// True for nix, flox and devbox, each of which installs bash and
    /// coreutils. False for swift until measured: the host's `/bin` and
    /// `/usr/bin` are its provider grants, but no boundary test has run on
    /// it, and Seatbelt's refusals need not read the way these tests expect.
    pub boundary_probes: bool,
    /// The row has `python3` and `curl` inside the sandbox: the clients and
    /// servers the network tests probe with (a UDP round trip, an HTTP
    /// request through the egress proxy, a listener on a declared port).
    ///
    /// Shipped by the rows rather than rewritten in shell, because a shell
    /// probe is weaker: the UDP test needs to see a *reply*, and bash's
    /// `/dev/udp` can only send. True for nix, flox and devbox, which install
    /// both. False for the Nix-free row, which has neither, and for swift,
    /// whose host `/usr/bin/python3` and `curl` are unmeasured inside its
    /// sandbox -- set it once someone has run the network tests there.
    pub network_probes: bool,
}

/// One row of the matrix: a project of a given provider's shape, set up on
/// this host and ready for `up`.
///
/// **`setup` is not on this trait**, unlike design.md's sketch, because an
/// associated function returning `Self` is not object-safe and the whole
/// point is handing tests a `&mut dyn ProviderFixture`. Construction is
/// [`fixture_for`]/[`for_each_row`] instead; the trait carries only what a
/// test asks of a row it already has.
pub trait ProviderFixture: Sync {
    /// The row's name, for reporting. Tests must not branch on it.
    fn name(&self) -> &'static str;

    fn capabilities(&self) -> ProviderCapabilities;

    /// The project this row created, with a `devcroft.toml` already in it.
    fn project_root(&self) -> &Path;

    /// The sandbox name the row's `devcroft.toml` declares.
    fn sandbox_name(&self) -> &str;

    /// Change the project so its environment fingerprint changes.
    ///
    /// On the trait because a shared staleness test cannot know what to
    /// touch: the fingerprint comes from `manifest.toml` + lock for flox,
    /// `flake.nix` + `flake.lock` for nix, `devbox.json` + lock for devbox.
    fn mutate_to_drift(&mut self);

    /// Bring this row's sandbox up.
    ///
    /// **On the trait because rows do not all reach `up` the same way**, and
    /// pretending they do would push a `cfg` into every neutral test. A real
    /// provider row names its provider in `devcroft.toml` and goes through
    /// the ordinary public `up`; a row with no provider at all has to go
    /// through the injection seam. Which of those a row is stays the row's
    /// business, exactly like `setup` and `mutate_to_drift`.
    fn bring_up(&self, opts: &devcroft::lifecycle::UpOptions) -> UpResult {
        self.bring_up_with(&self.manifest(), opts)
    }

    /// `up` this row's project under a manifest the test built, not the
    /// one on disk -- for a second sandbox of the same project (a git
    /// worktree's shape), which differs only in its name.
    fn bring_up_with(
        &self,
        manifest: &devcroft::config::Manifest,
        opts: &devcroft::lifecycle::UpOptions,
    ) -> UpResult {
        devcroft::lifecycle::up(manifest, self.project_root(), opts)
    }

    /// This row's sandbox status.
    ///
    /// On the trait for the same reason `bring_up` is: a row with no
    /// provider to name has to go through the injection seam, and pushing
    /// that difference into every neutral test as a `cfg` was the
    /// alternative.
    fn status(
        &self,
    ) -> Result<devcroft::lifecycle::SandboxStatus, devcroft::lifecycle::StatusError> {
        devcroft::lifecycle::status(&self.manifest())
    }

    /// The manifest this row wrote, parsed.
    fn manifest(&self) -> devcroft::config::Manifest {
        let text = std::fs::read_to_string(self.project_root().join("devcroft.toml")).unwrap();
        devcroft::config::parse(&text).unwrap().0
    }
}

type UpResult = Result<devcroft::lifecycle::UpOutcome, devcroft::lifecycle::UpError>;

// ---------------------------------------------------------------------
// Rows
// ---------------------------------------------------------------------

/// The multi-system flake the nix row builds on.
///
/// Systems are enumerated rather than derived: `builtins.currentSystem` is
/// unavailable in pure flake evaluation, and a flake declaring only
/// `aarch64-linux` fails on an Apple Silicon host with "does not provide
/// attribute devShells.aarch64-darwin.default" — a fixture bug that reads
/// exactly like a provider regression. Same shape
/// `tests/nix_provider_e2e.rs` already proved out.
///
/// `bash` and `coreutils` are in it deliberately: `own-policy-baseline`
/// removed host toolchain access, so a bare `mkShell` leaves a sandbox with
/// no shell devcroft is allowed to run, and `up` refuses rather than
/// starting one that cannot work.
const NIX_FLAKE: &str = r#"
{
  description = "devcroft test-runtime-fixture nix row";
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" "x86_64-darwin" "aarch64-darwin" ];
      shellFor = system:
        let pkgs = import nixpkgs { inherit system; };
        in pkgs.mkShell {
          packages = [ pkgs.bash pkgs.coreutils pkgs.python3 pkgs.curl ];
          DEVCROFT_FIXTURE_ROW = "nix";
        };
    in {
      devShells = builtins.listToAttrs (map (system: {
        name = system;
        value = { default = shellFor system; };
      }) systems);
    };
}
"#;

pub struct NixRow {
    root: PathBuf,
    sandbox: String,
}

impl ProviderFixture for NixRow {
    fn name(&self) -> &'static str {
        "nix"
    }
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            services: false,
            activation_hook: false,
            external_utils: true,
            cli_drivable: true,
            staleness: true,
            signal_traps: true,
            boundary_probes: true,
            network_probes: true,
        }
    }
    fn project_root(&self) -> &Path {
        &self.root
    }
    fn sandbox_name(&self) -> &str {
        &self.sandbox
    }
    fn mutate_to_drift(&mut self) {
        // The fingerprint is a content hash of `flake.nix` + `flake.lock`,
        // so any real edit to the flake moves it. A comment is enough and
        // avoids re-locking, which would need the network.
        let p = self.root.join("flake.nix");
        let mut s = std::fs::read_to_string(&p).unwrap();
        s.push_str("\n# drifted by the fixture\n");
        std::fs::write(&p, s).unwrap();
    }
}

pub struct FloxRow {
    root: PathBuf,
    sandbox: String,
}

impl ProviderFixture for FloxRow {
    fn name(&self) -> &'static str {
        "flox"
    }
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            services: true,
            activation_hook: true,
            external_utils: true,
            cli_drivable: true,
            staleness: true,
            signal_traps: true,
            boundary_probes: true,
            network_probes: true,
        }
    }
    fn project_root(&self) -> &Path {
        &self.root
    }
    fn sandbox_name(&self) -> &str {
        &self.sandbox
    }
    fn mutate_to_drift(&mut self) {
        let p = self.root.join(".flox/env/manifest.toml");
        let mut s = std::fs::read_to_string(&p).unwrap();
        s.push_str("\n# drifted by the fixture\n");
        std::fs::write(&p, s).unwrap();
    }
}

pub struct DevboxRow {
    root: PathBuf,
    sandbox: String,
}

impl ProviderFixture for DevboxRow {
    fn name(&self) -> &'static str {
        "devbox"
    }
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            services: false,
            activation_hook: false,
            external_utils: true,
            cli_drivable: true,
            staleness: true,
            signal_traps: true,
            boundary_probes: true,
            network_probes: true,
        }
    }
    fn project_root(&self) -> &Path {
        &self.root
    }
    fn sandbox_name(&self) -> &str {
        &self.sandbox
    }
    fn mutate_to_drift(&mut self) {
        let p = self.root.join("devbox.json");
        let mut s = std::fs::read_to_string(&p).unwrap();
        // devbox.json is JSONC, so a trailing comment is valid and does not
        // disturb the package set.
        s.push_str("\n// drifted by the fixture\n");
        std::fs::write(&p, s).unwrap();
    }
}

/// The swift row: the artifact tier's representative in the matrix, and
/// the only row whose environment is the host's toolchain rather than a
/// store. macOS only, like the provider.
#[cfg(feature = "research-swift-provider")]
pub struct SwiftRow {
    root: PathBuf,
    sandbox: String,
}

#[cfg(feature = "research-swift-provider")]
impl ProviderFixture for SwiftRow {
    fn name(&self) -> &'static str {
        "swift"
    }
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            services: false,
            activation_hook: false,
            // The host's `/usr/bin` and `/bin` are provider grants on this
            // tier — `pwd`, `sleep`, `wc` are all there.
            external_utils: true,
            cli_drivable: true,
            // `Package.swift` is in the fingerprint.
            staleness: true,
            signal_traps: true,
            // Unmeasured: the host's `/bin/bash` and `/bin/cat` are inside the
            // provider's grants, but no boundary test has run on this row.
            boundary_probes: false,
            network_probes: false,
        }
    }
    fn project_root(&self) -> &Path {
        &self.root
    }
    fn sandbox_name(&self) -> &str {
        &self.sandbox
    }
    fn mutate_to_drift(&mut self) {
        let p = self.root.join("Package.swift");
        let mut s = std::fs::read_to_string(&p).unwrap();
        s.push_str("\n// drifted by the fixture\n");
        std::fs::write(&p, s).unwrap();
    }
}

// ---------------------------------------------------------------------
// Setup
// ---------------------------------------------------------------------

/// A project root short enough for `sun_path` and already canonical.
///
/// Both halves are lessons this suite keeps relearning: the service
/// supervisor's socket lives at `<root>/.devcroft/<name>/run/svc.sock` and
/// overflows 103 bytes under macOS's `$TMPDIR`, and `/tmp` on macOS is a
/// symlink whose un-canonicalized spelling a sandbox is refused
/// (docs/known-gaps.md).
fn fixture_root(row: &str, tag: &str) -> PathBuf {
    let root = PathBuf::from(format!("/tmp/dcfx-{row}-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root.canonicalize().unwrap()
}

fn write_manifest(root: &Path, sandbox: &str, provider: &str) {
    std::fs::write(
        root.join("devcroft.toml"),
        format!("[sandbox]\nname = {sandbox:?}\n\n[env]\nprovider = {provider:?}\n"),
    )
    .unwrap();
    approve_checkout(root);
}

/// What differs between the flox fixture's manifest and the manifest its
/// lock was made from, or `None` if the lock still matches. Compares the
/// parts this fixture sets -- packages and systems -- since flox fills the
/// locked copy with defaults the hand-written file leaves out.
fn flox_fixture_drift(fixture: &Path) -> Option<String> {
    let manifest: toml::Table =
        toml::from_str(&std::fs::read_to_string(fixture.join("env/manifest.toml")).unwrap())
            .unwrap();
    let manifest = serde_json::to_value(manifest).unwrap();
    let lock: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(fixture.join("env/manifest.lock")).unwrap())
            .unwrap();
    ["install", "options"].into_iter().find_map(|key| {
        (manifest.get(key) != lock["manifest"].get(key)).then(|| format!("`{key}` differs"))
    })
}

/// Copy a small directory tree (a fixture), files and directories only.
fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap().flatten() {
        let (src, dst) = (entry.path(), to.join(entry.file_name()));
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&src, &dst);
        } else {
            std::fs::copy(&src, &dst).unwrap();
        }
    }
}

/// Why a row could not be set up. Carried rather than discarded so the
/// matrix can name the reason instead of printing a bare "skip".
pub struct Unavailable(pub String);

fn setup_nix(tag: &str) -> Result<Box<dyn ProviderFixture>, Unavailable> {
    // Probes the *capability*, never the binary: `nix flake --help`
    // succeeds against an unreachable store, which is the mistake this
    // project has documented more than once.
    if !Command::new("nix")
        .args(["flake", "--help"])
        .output()
        .is_ok_and(|o| o.status.success())
    {
        return Err(Unavailable("a flakes-enabled nix is not on PATH".into()));
    }
    if !devcroft::provider::host_can_build_nix_closures() {
        return Err(Unavailable("this host cannot build nix closures".into()));
    }
    let root = fixture_root("nix", tag);
    std::fs::write(root.join("flake.nix"), NIX_FLAKE).unwrap();
    let lock = Command::new("nix")
        .arg("flake")
        .arg("lock")
        .arg(&root)
        .output()
        .map_err(|e| Unavailable(format!("nix flake lock could not run: {e}")))?;
    if !lock.status.success() {
        return Err(Unavailable(format!(
            "nix flake lock failed (likely no network for nixpkgs): {}",
            String::from_utf8_lossy(&lock.stderr).trim()
        )));
    }
    let sandbox = format!("fxnix{tag}{}", std::process::id());
    write_manifest(&root, &sandbox, "nix");
    Ok(Box::new(NixRow { root, sandbox }))
}

fn setup_flox(tag: &str) -> Result<Box<dyn ProviderFixture>, Unavailable> {
    if Command::new("flox").arg("--version").output().is_err()
        || !devcroft::provider::host_can_build_nix_closures()
    {
        return Err(Unavailable(
            "flox is not on PATH, or this host has no reachable nix store".into(),
        ));
    }
    // A checked-in, already-locked environment, copied -- never `flox
    // install`. Since flox 1.4 resolving a manifest needs a FloxHub login,
    // so a row that resolved at setup skipped on every host without one,
    // and on the host this row was migrated on it had never run at all. Activating a locked environment needs no login (measured,
    // flox 1.14). Fresh resolution keeps its own test,
    // `tests/flox_fresh_resolution.rs`, which fails rather than skips.
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/flox-row/.flox");
    if !fixture.join("env/manifest.lock").is_file() {
        return Err(Unavailable(format!(
            "{} has no manifest.lock; run scripts/lock-flox-test-row.sh \
             (needs `flox auth login`) and commit the lock",
            fixture.display()
        )));
    }
    // A lock that no longer matches its manifest is not locked: flox would
    // re-resolve on first use, needing the very login this fixture exists
    // to avoid -- and, on a host that has one, silently, so the stale lock
    // would go unnoticed until it reached one that does not.
    if let Some(drift) = flox_fixture_drift(&fixture) {
        return Err(Unavailable(format!(
            "the flox row's lock is stale ({drift}); run \
             scripts/lock-flox-test-row.sh (needs `flox auth login`) and commit the lock"
        )));
    }
    let root = fixture_root("flox", tag);
    copy_tree(&fixture, &root.join(".flox"));
    let sandbox = format!("fxflox{tag}{}", std::process::id());
    write_manifest(&root, &sandbox, "flox");
    Ok(Box::new(FloxRow { root, sandbox }))
}

fn setup_devbox(tag: &str) -> Result<Box<dyn ProviderFixture>, Unavailable> {
    if !Command::new("devbox")
        .arg("version")
        .output()
        .is_ok_and(|o| o.status.success())
        || !devcroft::provider::host_can_build_nix_closures()
    {
        return Err(Unavailable(
            "devbox is not on PATH, or this host has no reachable nix store".into(),
        ));
    }
    let root = fixture_root("devbox", tag);
    if !Command::new("devbox")
        .arg("init")
        .current_dir(&root)
        .output()
        .is_ok_and(|o| o.status.success())
    {
        return Err(Unavailable("devbox init failed".into()));
    }
    // `devbox install` must run here, host-side: devcroft refuses to
    // provision if resolving would rewrite the lockfile, so a row that
    // handed `up` an unresolved project would fail at layer `provider` for
    // a reason that has nothing to do with the test.
    // python3 and curl are the network tests' probes (`network_probes`).
    for pkg in ["bash", "coreutils", "python3", "curl"] {
        let out = Command::new("devbox")
            .args(["add", pkg])
            .current_dir(&root)
            .output();
        match out {
            Ok(o) if o.status.success() => {}
            Ok(o) => {
                return Err(Unavailable(format!(
                    "devbox add {pkg} failed: {}",
                    String::from_utf8_lossy(&o.stderr).trim()
                )));
            }
            Err(e) => return Err(Unavailable(format!("devbox add could not run: {e}"))),
        }
    }
    // `add` records the package; `install` is what materializes and settles
    // the lockfile. Without this, devcroft refuses at layer `provider` --
    // "devbox resolved packages while capturing the environment and rewrote
    // devbox.lock" -- because provisioning must not resolve versions. Found
    // by running the matrix, not by reading: the `add`-only row got all the
    // way to `up` before failing.
    match Command::new("devbox")
        .arg("install")
        .current_dir(&root)
        .output()
    {
        Ok(o) if o.status.success() => {}
        Ok(o) => {
            return Err(Unavailable(format!(
                "devbox install failed: {}",
                String::from_utf8_lossy(&o.stderr).trim()
            )));
        }
        Err(e) => return Err(Unavailable(format!("devbox install could not run: {e}"))),
    }
    let sandbox = format!("fxdbx{tag}{}", std::process::id());
    write_manifest(&root, &sandbox, "devbox");
    Ok(Box::new(DevboxRow { root, sandbox }))
}

/// A dependency-free SwiftPM package with an unguarded Apple import, so
/// `up` draws no advice and needs no network: the toolchain resolves from
/// `xcode-select`, and the fixture is three files. Unavailable off macOS
/// — the provider refuses there by design — and where the toolchain does
/// not answer `swift -print-target-info`, which is resolution's own probe.
#[cfg(feature = "research-swift-provider")]
fn setup_swift(tag: &str) -> Result<Box<dyn ProviderFixture>, Unavailable> {
    if !cfg!(target_os = "macos") {
        return Err(Unavailable("the swift provider is macOS-only".into()));
    }
    if !Command::new("swift")
        .arg("-print-target-info")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        return Err(Unavailable(
            "no Swift toolchain answers `swift -print-target-info` on this host".into(),
        ));
    }
    let root = fixture_root("swift", tag);
    std::fs::create_dir_all(root.join("Sources/app")).unwrap();
    std::fs::write(
        root.join("Package.swift"),
        "// swift-tools-version:5.9\nimport PackageDescription\n\
         let package = Package(name: \"app\", targets: [.executableTarget(name: \"app\")])\n",
    )
    .unwrap();
    std::fs::write(
        root.join("Sources/app/main.swift"),
        "import AppKit\nprint(\"fixture\")\n",
    )
    .unwrap();
    let sandbox = format!("fxswift{tag}{}", std::process::id());
    write_manifest(&root, &sandbox, "swift");
    Ok(Box::new(SwiftRow { root, sandbox }))
}

// ---------------------------------------------------------------------
// The Nix-free row (`add-nix-free-test-row`)
//
// Behind `test-support` because it drives `up` through the injection seam,
// which only exists under that feature. A default `cargo test` therefore
// does not have this row at all -- which is also the strongest possible
// form of "it is not the default".
// ---------------------------------------------------------------------

/// Where this row finds its shell.
///
/// **Provisioning the binary is deliberately not this row's job yet.** How
/// it gets there -- fetched and hash-pinned, vendored, or built from source
/// -- is an open decision in `add-nix-free-test-row` with supply-chain and
/// licence consequences, and picking one silently here would settle it by
/// accident. So the row consumes a shell someone else put in place and
/// reports itself unavailable, with instructions, when nobody has.
///
/// Measured on macOS 15.7.4: a `dash` built from source (6s with the Xcode
/// command-line tools) works end to end -- `up` reaches `Started`, the
/// shell resolves inside the row's own grant, and a real session returns
/// its output. That is what this row is waiting for a supply story for, not
/// a hypothesis.
#[cfg(feature = "test-support")]
const ROW_SHELL_ENV: &str = "DEVCROFT_TEST_ROW_SHELL";

/// The shell this row uses by default: devcroft's own `examples/test-row-sh`,
/// a one-line wrapper around the `brush` crate.
///
/// Located beside the build's own artifacts rather than built here, so a
/// fixture never shells out to cargo mid-suite. `cargo build --example
/// test-row-sh` puts it there; the row reports itself unavailable, with that
/// command, when it is missing.
fn bundled_row_shell() -> Option<PathBuf> {
    let candidate = row_shell_path()?;
    candidate.is_file().then_some(candidate)
}

/// Where `cargo build --example test-row-sh` puts the row's shell:
/// `<artifact dir>/examples/test-row-sh`.
///
/// **From `CARGO_BIN_EXE_devcroft`, not from the test binary.** This used to
/// walk up from `current_exe()` (`target/<profile>/deps/<test>`). Newer cargo
/// puts test binaries under the build directory
/// (`target/<profile>/build/devcroft/<hash>/out/`), which made the walk land
/// in the wrong directory, and every test row skipped as "not built" while
/// the shell was there (measured 2026-12-13, cargo 1.100). The devcroft
/// binary is always in the artifact directory, next to `examples/`.
fn row_shell_path() -> Option<PathBuf> {
    Some(
        Path::new(env!("CARGO_BIN_EXE_devcroft"))
            .parent()?
            .join("examples")
            .join("test-row-sh"),
    )
}

/// The Nix-free row: a shell devcroft builds itself (`examples/test-row-sh`,
/// the `brush` crate plus three uutils), in a directory the row declares as
/// its provider grant.
///
/// **What a green board from this row is not evidence for.** Its shell is an
/// ordinary host-linked binary: on Linux it loads the *host's*
/// `/lib/ld-linux-*.so` and glibc, which the sandbox can read only because
/// the baseline grants them to the host-linked keeper
/// (`policy::KEEPER_SYSTEM_READ`) and sessions inherit that. So this row
/// never exercises a closure's own loader (`/nix/store/…/ld-linux`), the
/// `/lib` -> merged-`/usr` path `fleet::mount::setup_merged_usr_compat`
/// exists for, or any library resolution a real toolchain does. It is not
/// evidence that a toolchain runs inside the sandbox or its mount view.
/// `every_row_resolves_its_shell_out_of_the_closure` passes for it because
/// it checks where the shell *is*, not what the shell loads.
///
/// The row was planned as a static BusyBox (`add-nix-free-test-row` group
/// 3), and this limit was written as "no dynamic loader". That change's
/// design.md N6 replaced the plan with `brush`, which is dynamically linked
/// (measured with `ldd`, 2026-11-10): the limit is the same, the mechanism
/// is the opposite.
///
/// On macOS the same source compiles natively and links the host's
/// `libSystem`, the only option there. No run on macOS since the move to
/// `brush` is recorded.
#[cfg(feature = "test-support")]
pub struct NixFreeRow {
    root: PathBuf,
    sandbox: String,
    dir: PathBuf,
}

/// The row owns its environment directory; `for_each_row` only knows
/// about the project root.
#[cfg(feature = "test-support")]
impl Drop for NixFreeRow {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[cfg(feature = "test-support")]
impl ProviderFixture for NixFreeRow {
    fn name(&self) -> &'static str {
        "test"
    }
    fn capabilities(&self) -> ProviderCapabilities {
        // No `process-compose` shipped, so no services. Deciding whether to
        // ship one is `add-nix-free-test-row` task 4.1; until then a neutral
        // services test skips on this row by capability, never by name.
        ProviderCapabilities {
            services: false,
            activation_hook: false,
            // The row's shell binary is multi-call: it is symlinked as
            // `pwd`, `sleep` and `echo` too, so `Command::new("pwd")` finds
            // a real binary rather than needing a shell builtin.
            external_utils: true,
            // Structural: the CLI resolves a provider from the manifest, and
            // this row's provider exists only in-process.
            cli_drivable: false,
            // True since `status_with_provider` landed: the row's own
            // fingerprint is now what `status` compares against.
            staleness: true,
            signal_traps: false,
            boundary_probes: false,
            network_probes: false,
        }
    }
    fn project_root(&self) -> &Path {
        &self.root
    }
    fn sandbox_name(&self) -> &str {
        &self.sandbox
    }
    fn mutate_to_drift(&mut self) {
        // This row's "environment definition" is the directory it owns, and
        // its fingerprint is supplied by the fixture rather than read off a
        // provider manifest -- so drifting means changing what the row will
        // report, which the marker file below stands in for.
        let p = self.dir.join("fingerprint");
        let current = std::fs::read_to_string(&p).unwrap_or_default();
        std::fs::write(&p, format!("{current}drift\n")).unwrap();
    }

    /// Through the seam, because this row has no provider to name.
    /// `bring_up` reaches it through the trait's default.
    fn bring_up_with(
        &self,
        manifest: &devcroft::config::Manifest,
        opts: &devcroft::lifecycle::UpOptions,
    ) -> UpResult {
        devcroft::test_support::up_with_provider(manifest, &self.root, opts, self)
    }

    /// Also through the seam: without it, `status` would re-derive a
    /// provider from the manifest and compare this row's recorded
    /// fingerprint against a different provider's — which is precisely why
    /// staleness was unassertable for injected rows before
    /// `status_with_provider` existed.
    fn status(
        &self,
    ) -> Result<devcroft::lifecycle::SandboxStatus, devcroft::lifecycle::StatusError> {
        devcroft::test_support::status_with_provider(&self.manifest(), Some(self))
    }
}

/// The row is its own `ProviderEntry`: it resolves to the directory it
/// built, fingerprints from the marker `mutate_to_drift` edits, and reports
/// a **real provider's name** -- `static_name` becomes `Origin::Provider` in
/// `policy --render`, and `provider-injection-seam` requires no origin token
/// exist that a real provider could not emit.
#[cfg(feature = "test-support")]
impl devcroft::provider::ProviderEntry for NixFreeRow {
    fn resolve(
        &self,
        _project_root: &Path,
    ) -> Result<devcroft::provider::Resolution, devcroft::provider::ProviderError> {
        let mut env = std::collections::BTreeMap::new();
        env.insert(
            "PATH".to_string(),
            self.dir.join("bin").to_string_lossy().into_owned(),
        );
        Ok(devcroft::provider::Resolution {
            env,
            unset: Vec::new(),
            read_only_grants: vec![self.dir.to_string_lossy().into_owned()],
            activation_script: None,
            services: devcroft::provider::ServiceSupport::Unsupported,
            ran_activation_hook: false,
        })
    }

    fn fingerprint(
        &self,
        _project_root: &Path,
    ) -> Result<String, devcroft::provider::ProviderError> {
        Ok(std::fs::read_to_string(self.dir.join("fingerprint")).unwrap_or_default())
    }

    fn static_name(&self) -> &'static str {
        "nix"
    }

    /// The row stands in for a store-backed closure provider, so it
    /// reports the tier such a provider reports. Answering it is not
    /// optional: `ProviderEntry` requires it precisely so an injected
    /// provider cannot leave `up` to re-derive a tier from a name the
    /// seam exists to bypass.
    fn tier(&self) -> devcroft::provider::Tier {
        devcroft::provider::Tier::Closure
    }

    fn untrusted_checkout_policy(&self) -> devcroft::provider::UntrustedProviderPolicy {
        // Synthetic in-process test row: evaluates no repository code.
        devcroft::provider::UntrustedProviderPolicy::Allowed
    }
}

/// Approve `project_root`'s `devcroft.toml` by exact SHA-256 for tests that
/// exercise trusted-checkout behavior (`add-manifest-approval` Task 6.1).
pub fn approve_checkout(project_root: &Path) {
    let loaded = devcroft::config::load_verified_at(project_root)
        .unwrap_or_else(|e| panic!("approve_checkout {}: {e}", project_root.display()));
    devcroft::trust::approve(&loaded, devcroft::trust::default_has_own_netns())
        .unwrap_or_else(|e| panic!("approve_checkout {}: {e}", project_root.display()));
}

/// Runs `shell -c "exit 0"` and waits at most `timeout` for it.
///
/// **The bounded wait is the point, not defensiveness.** A copied macOS
/// platform binary does not fail when executed -- it hangs, measured -- and
/// a fixture that blocks forever on setup reads as a slow test rather than
/// a broken row. So the row proves its shell answers before handing it to
/// `up`, and a shell that does not answer makes the row unavailable.
///
/// **It does not reap the process it gave up on, and that is deliberate.**
/// Measured: a copied macOS platform binary lands in state `UE` --
/// uninterruptible kernel wait, exiting -- where it survives `SIGKILL`.
/// `kill()` then `wait()` therefore blocks forever, which is how the first
/// version of this function turned a five-second bound into a ten-minute
/// hang. The signal is still sent, on the chance the process is merely
/// slow; nothing waits for the answer.
///
/// The consequence worth knowing: probing a bad candidate can leak an
/// unkillable process for the life of the machine. So this is a last line
/// of defence, not a licence to point the row at a copied system binary --
/// there is no userspace way to clean that up afterwards.
#[cfg(feature = "test-support")]
fn shell_answers(shell: &Path, timeout: std::time::Duration) -> bool {
    let Ok(mut child) = Command::new(shell)
        .args(["-c", "exit 0"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    else {
        return false;
    };
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    // Signalled but deliberately not reaped -- see the doc.
                    let _ = child.kill();
                    return false;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(_) => return false,
        }
    }
}

#[cfg(feature = "test-support")]
fn setup_test_row(tag: &str) -> Result<Box<dyn ProviderFixture>, Unavailable> {
    // The bundled shell by default; the env var stays as an override for
    // trying a different one without editing code.
    let shell = match std::env::var(ROW_SHELL_ENV) {
        Ok(p) => PathBuf::from(p),
        Err(_) => match bundled_row_shell() {
            Some(p) => {
                // Older than its source means the row would run a shell
                // that is not the one in the tree. `cargo test --test <file>`
                // does not rebuild examples, so this happens silently -- a
                // fix to the shim then appears not to work (it did, on
                // 2026-11-09, for a whole debugging round).
                let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/test-row-sh.rs");
                let mtime = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
                if let (Some(bin), Some(src)) = (mtime(&p), mtime(&src))
                    && bin < src
                {
                    return Err(Unavailable(
                        "the row's shell is older than examples/test-row-sh.rs; run \
                         `cargo build --example test-row-sh --features test-support`"
                            .to_string(),
                    ));
                }
                p
            }
            None => {
                return Err(Unavailable(
                    "the row's shell is not built; run `cargo build --example \
                     test-row-sh` (or set DEVCROFT_TEST_ROW_SHELL to another \
                     POSIX shell that is not from the nix store or the host)"
                        .to_string(),
                ));
            }
        },
    };
    if !shell.is_file() {
        return Err(Unavailable(format!(
            "{ROW_SHELL_ENV}={} is not a file",
            shell.display()
        )));
    }
    if !shell_answers(&shell, std::time::Duration::from_secs(5)) {
        return Err(Unavailable(format!(
            "{} did not answer `-c 'exit 0'` within 5s; a copied macOS platform \
             binary hangs exactly like this",
            shell.display()
        )));
    }

    // Under cargo's per-target scratch dir, **not** `/tmp`: the baseline
    // grants `/tmp` read-write, so a row environment there was reachable
    // whether or not `up` folded the row's grant into the policy -- the row
    // could not have caught that grant going missing, and `why` credited
    // the baseline for it. `/nix/store` has no such cover, so neither should
    // this. The path-length and macOS-symlink reasons `fixture_root` uses
    // `/tmp` for are about the *project* root (the supervisor socket lives
    // there), which stays where it was.
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("dcfx-testrow-env-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dir = dir.canonicalize().unwrap();
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    // A hard link where possible: the shell is ~146 MB unoptimized, and a
    // copy per row per test filled 9.9 GB of `/tmp` before this row had a
    // `Drop` (measured, 2026-11-09). A link is still a file inside the row's
    // own grant, which is what the shell guard checks; a symlink would not
    // be, since it resolves to `target/debug/examples`.
    std::fs::hard_link(&shell, bin.join("sh"))
        .or_else(|_| std::fs::copy(&shell, bin.join("sh")).map(|_| ()))
        .map_err(|e| Unavailable(format!("could not place the row's shell: {e}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(bin.join("sh"), std::fs::Permissions::from_mode(0o755));
    }
    // The same binary under the names devcroft's keeper will `Command::new`.
    // It dispatches on `argv[0]`, busybox-style, so one file is the row's
    // whole userland — a shell builtin cannot satisfy `Command::new("pwd")`,
    // which is what an `exec -- pwd` actually reaches.
    for util in ["pwd", "sleep", "echo"] {
        let link = bin.join(util);
        let _ = std::fs::remove_file(&link);
        #[cfg(unix)]
        if std::os::unix::fs::symlink("sh", &link).is_err() {
            // A filesystem without symlinks: copy instead, so the row still
            // works rather than losing the capability silently.
            let _ = std::fs::copy(bin.join("sh"), &link);
        }
    }
    std::fs::write(dir.join("fingerprint"), "base\n").unwrap();

    let root = fixture_root("testrow", tag);
    let sandbox = format!("fxtest{tag}{}", std::process::id());
    // No `[env] provider` line: this row drives `up` through the seam, so
    // the manifest's provider is never consulted. It still needs a manifest
    // for the sandbox name.
    std::fs::write(
        root.join("devcroft.toml"),
        format!("[sandbox]\nname = {sandbox:?}\n"),
    )
    .unwrap();

    Ok(Box::new(NixFreeRow { root, sandbox, dir }))
}

/// How a row is built: given a tag, either a ready fixture or the reason
/// this host cannot provide one.
type SetupFn = fn(&str) -> Result<Box<dyn ProviderFixture>, Unavailable>;

/// Every row this contract knows, in matrix order.
const ROWS: &[(&str, SetupFn)] = &[
    ("nix", setup_nix),
    ("flox", setup_flox),
    ("devbox", setup_devbox),
    // Only in a research build (`exclude-swift-from-standard-build`).
    #[cfg(feature = "research-swift-provider")]
    ("swift", setup_swift),
    // Only under `test-support`, because it drives `up` through the
    // injection seam. A default `cargo test` does not have this row at all,
    // which is the strongest available form of "it is not the default".
    #[cfg(feature = "test-support")]
    ("test", setup_test_row),
];

/// The default row when `DEVCROFT_TEST_PROVIDER` is unset.
///
/// Nix flakes, not a synthetic row: local `cargo test` should stay
/// realistic — a real closure, a shell resolved out of it, a real loader —
/// and the cheap row has to be asked for by name. A developer running the
/// suite is entitled to assume they ran the realistic one.
const DEFAULT_ROW: &str = "nix";

/// Run `body` against every row this selection covers, reporting each
/// row's outcome.
///
/// Selection: `DEVCROFT_TEST_PROVIDER` unset → the default row;
/// `nix|flox|devbox` (and `swift` in a research build) → that row; `all` → every row, skipping the ones this
/// host cannot set up.
///
/// **No fallback, ever.** A row that cannot be set up is reported as
/// skipped, by name and with the reason — it is never silently replaced by
/// a cheaper one.
///
/// **What a skip then does to the run depends on whether anything ran at
/// all**, and this is the rule that took a measurement to settle:
///
/// - default row unavailable → **fail**, with the remedy. Nobody asked for
///   it explicitly, so a developer who runs `cargo test` and sees green
///   must not have been quietly moved to something weaker.
/// - one explicitly-selected row, unavailable → **fail**. The report says
///   "skip", but the run does not pass: someone asked for that row
///   specifically and it did not run, so a green board would mean exactly
///   "nothing was tested". A CI job named `integration-devbox` that goes
///   green on a runner with no devbox is the trap this whole contract
///   exists to close.
/// - `=all`, some rows unavailable → those rows skip and the run passes on
///   the rest. Only if *every* row skipped does it fail.
///
/// The first draft of this change's task 6.2 said the opposite for the
/// middle case ("only an unavailable one skips"). Running it is what showed
/// that to be the wrong half of the trade; the task is corrected rather
/// than the behaviour.
pub fn for_each_row(tag: &str, body: impl Fn(&mut dyn ProviderFixture)) {
    let selection = std::env::var("DEVCROFT_TEST_PROVIDER").ok();
    let explicit = selection.is_some();
    let selection = selection.unwrap_or_else(|| DEFAULT_ROW.to_string());

    let wanted: Vec<_> = if selection == "all" {
        ROWS.iter().collect()
    } else {
        match ROWS.iter().find(|(n, _)| *n == selection) {
            Some(row) => vec![row],
            None => panic!(
                "DEVCROFT_TEST_PROVIDER={selection:?} names no row; known rows: \
                 {}, or `all`",
                ROWS.iter().map(|(n, _)| *n).collect::<Vec<_>>().join(", ")
            ),
        }
    };

    let mut report: Vec<String> = Vec::new();
    let mut ran = 0usize;
    let mut failed = 0usize;
    for (name, setup) in wanted {
        match setup(tag) {
            Ok(mut fx) => {
                // Caught so a failing row still leaves a matrix behind. The
                // first version let the panic escape, and the whole report
                // went with it: `=all` printed nothing at all, so a run
                // covering three rows told you about one. The run still
                // fails below -- an available-but-broken row is a failure,
                // never a skip -- it just fails legibly.
                let outcome =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| body(fx.as_mut())));
                // `rm` takes the state dir and its lock file together; a
                // row whose body already removed the sandbox makes this a
                // no-op.
                let _ = devcroft::lifecycle::rm(fx.sandbox_name());
                let _ = std::fs::remove_dir_all(fx.project_root());
                match outcome {
                    Ok(()) => {
                        report.push(format!("{name} ok"));
                        ran += 1;
                    }
                    Err(_) => {
                        report.push(format!("{name} FAILED"));
                        failed += 1;
                    }
                }
            }
            Err(Unavailable(reason)) => {
                // The default row is the one case where unavailability is a
                // failure rather than a skip -- see this function's doc.
                if !explicit {
                    panic!(
                        "the default test row ({name}) could not be set up: {reason}\n\
                         devcroft's suite defaults to a real Nix environment on purpose. \
                         It will not fall back to something cheaper behind your back; \
                         select another row explicitly with \
                         DEVCROFT_TEST_PROVIDER=test (no Nix needed, with --features \
                         test-support) or flox|devbox|all."
                    );
                }
                // One line, whatever the provider printed: flox's errors
                // run to four lines, and a matrix entry that wraps reads as
                // the rows after it having vanished.
                let reason = reason.split_whitespace().collect::<Vec<_>>().join(" ");
                report.push(format!("{name} skip({reason})"));
            }
        }
    }

    eprintln!("provider matrix [{tag}]: {}", report.join(", "));

    // An available row that failed fails the run. Reported after the matrix
    // rather than at the moment of failure so `=all` still tells you about
    // the rows that came after it.
    assert_eq!(failed, 0, "row(s) failed: {}", report.join(", "));

    // A run in which every row skipped is not a pass. Without this the
    // matrix would be greenest exactly when it tested nothing -- the
    // failure mode this whole contract exists to remove.
    assert!(
        ran > 0,
        "every selected row skipped, so this test asserted nothing: {}",
        report.join(", ")
    );
}

/// A second, independent project on the same row as `fx`, for a test that
/// needs two sandboxes at once (`tests/concurrency_and_suspend.rs`).
///
/// Looks the row up by name, which is not the branching the name rule
/// forbids: nothing here behaves differently per row, it only asks the same
/// row for another instance. The row was set up once already, so failing
/// to set it up again is a failure, not a skip.
pub fn another_of(fx: &dyn ProviderFixture, tag: &str) -> Box<dyn ProviderFixture> {
    let (_, setup) = ROWS
        .iter()
        .find(|(n, _)| *n == fx.name())
        .expect("a row that is running is in ROWS");
    match setup(tag) {
        Ok(other) => other,
        Err(Unavailable(reason)) => panic!("row {} set up once but not twice: {reason}", fx.name()),
    }
}

/// Single-row convenience for tests that cannot be written as a closure.
///
/// Same selection and same no-fallback rule as [`for_each_row`], but it
/// returns `None` on an unavailable explicitly-selected row so the caller
/// can skip. Prefer `for_each_row`, which cannot forget to report.
pub fn fixture_for(tag: &str) -> Option<Box<dyn ProviderFixture>> {
    let selection = std::env::var("DEVCROFT_TEST_PROVIDER").ok();
    let explicit = selection.is_some();
    let selection = selection.unwrap_or_else(|| DEFAULT_ROW.to_string());
    let name = if selection == "all" {
        DEFAULT_ROW
    } else {
        &selection
    };
    let (name, setup) = ROWS
        .iter()
        .find(|(n, _)| *n == name)
        .unwrap_or_else(|| panic!("DEVCROFT_TEST_PROVIDER={selection:?} names no row"));
    match setup(tag) {
        Ok(fx) => Some(fx),
        Err(Unavailable(reason)) => {
            assert!(
                explicit,
                "the default test row ({name}) could not be set up: {reason}\n\
                 select another row explicitly with DEVCROFT_TEST_PROVIDER=flox|devbox."
            );
            eprintln!("skipping: row {name} unavailable: {reason}");
            None
        }
    }
}
