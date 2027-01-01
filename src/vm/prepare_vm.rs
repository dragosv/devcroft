//! Prepare a project's Nix environment inside a Linux preparation VM
//! (`align-vm-runtime-with-native` 4.2-4.3).
//!
//! Native `up` runs `nix print-dev-env --json` on `devShells.<system>.default`
//! on the host. VM mode runs the same command for `aarch64-linux`, but inside a
//! preparation VM: the bundle's preparation image supplies only the pinned Nix
//! bootstrap and a CA bundle, a copy of the bundle's empty store seed is mounted
//! at `/nix` read-write, and the project is shared read-write as it is to the
//! runtime VM. Egress goes through the host proxy to the exploration profile's
//! registries. The filled store disk is then published read-only for this
//! project and recipe, and the runtime VM mounts it at `/nix` read-only.
//!
//! A devbox project goes the same way (4.6), through a pinned Linux devbox from
//! the same cache. It runs on a copy of `devbox.json` and `devbox.lock`, because
//! devbox writes `.devbox/` beside them and the host's own copy of that holds
//! the native profile.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use super::cli_runtime::{
    VM_GUEST_EGRESS_PROXY_PORT, VmCliError, cleanup_stale_sockets, create_zeroed_private_disk,
    log_tail, probe_live_control, random_hex, send_live_shutdown, terminate_owned_helper_group,
};
use super::contract::{ErrorLayer, HostProcessIdentity};
use super::launcher::{
    HelperArtifactInput, HelperLaunchFileV1, HelperProtection, HelperShare, MAX_SOCKET_PATH_BYTES,
    ShareRole, StoreMode, prepare_instance_layout, spawn_detached_helper,
    write_private_launch_record,
};
use super::lifecycle::is_owned_helper_alive;
use super::sha256::sha256_hex;
use super::transport::VmKeeperClient;
use crate::keeper::protocol::{Frame, SpawnRequest};

/// The accepted cold-preparation threshold (`fixtures/no-go-thresholds.json`).
const PREPARATION_TIMEOUT: Duration = Duration::from_secs(600);
const READY_TIMEOUT: Duration = Duration::from_secs(45);
const MAX_PROFILE_BYTES: usize = 32 * 1024 * 1024;

/// The Linux devbox a preparation VM runs: `devbox` at nixpkgs
/// 0e251e24a4f24e036a084b6b4b2d2491af4167f4, fetched from cache.nixos.org,
/// whose signature Nix checks.
const DEVBOX_LINUX_ARM64: &str = "/nix/store/s7wm5m22a393yax3sfsb5zpx5i0fgyhn-devbox-0.17.5";

/// The providers a preparation VM can resolve for the guest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreparedProvider {
    Nix,
    Devbox,
}

impl PreparedProvider {
    pub fn from_name(provider: &str) -> Option<Self> {
        match provider {
            "nix" => Some(Self::Nix),
            "devbox" => Some(Self::Devbox),
            _ => None,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Nix => "nix",
            Self::Devbox => "devbox",
        }
    }

    /// What `up` and `status` call the project's definition.
    pub const fn definition(self) -> &'static str {
        match self {
            Self::Nix => "nix flake",
            Self::Devbox => "devbox",
        }
    }
}

/// Where a preparation boots from and what it may reach.
pub struct NixPreparation<'a> {
    pub provider: PreparedProvider,
    pub sandbox_name: &'a str,
    pub project_root: &'a Path,
    pub controller_dir: &'a Path,
    pub helper: &'a Path,
    pub kernel: HelperArtifactInput,
    pub initramfs: HelperArtifactInput,
    pub runtime: HelperArtifactInput,
    pub preparation_image: HelperArtifactInput,
    pub store_seed: &'a Path,
    /// What the project's flake must not change while it is evaluated.
    pub protect: &'a [HelperProtection],
}

/// A project's published store disk and the environment captured with it.
#[derive(Debug, Clone)]
pub struct PreparedStore {
    pub disk: PathBuf,
    pub sha256: String,
    pub recipe: String,
    pub env: BTreeMap<String, String>,
    pub reused: bool,
}

fn layered(layer: ErrorLayer, msg: impl Into<String>) -> VmCliError {
    VmCliError::layered(layer, msg.into())
}

fn io(e: impl std::fmt::Display) -> VmCliError {
    VmCliError::StateIo(e.to_string())
}

/// The recipe a store disk is valid for: this project's `flake.nix` and
/// `flake.lock`, for the guest's target. A changed lock prepares a new store.
fn recipe(provider: PreparedProvider, project_root: &Path) -> Result<String, VmCliError> {
    let recipe = match provider {
        PreparedProvider::Nix => crate::provider::nix::flake_fingerprint(project_root)
            .map(|f| format!("nix:aarch64-linux:{f}")),
        PreparedProvider::Devbox => crate::provider::devbox::locked_fingerprint(project_root)
            .map(|f| format!("devbox:aarch64-linux:{DEVBOX_LINUX_ARM64}:{f}")),
    }
    .map_err(|e| layered(ErrorLayer::Provider, e.to_string()))?;
    Ok(sha256_hex(recipe.as_bytes()))
}

fn prep_instance_dir(controller_dir: &Path) -> Result<PathBuf, VmCliError> {
    if let Some(parent) = controller_dir.parent() {
        fs::create_dir_all(parent).map_err(io)?;
        let canon = fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
        let candidate = canon.join("vm-prep");
        if candidate.join("control.sock").as_os_str().len() <= MAX_SOCKET_PATH_BYTES {
            return Ok(candidate);
        }
    }
    let digest = sha256_hex(controller_dir.to_string_lossy().as_bytes());
    let tmp = fs::canonicalize("/tmp").unwrap_or_else(|_| PathBuf::from("/tmp"));
    Ok(tmp.join(format!(
        "dc-vmprep-{}-{}",
        unsafe { libc::geteuid() },
        &digest[..12]
    )))
}

/// Removes a directory this user owns, and nothing else: the fallback path is
/// under the shared `/tmp`. A symlink there is left alone.
fn remove_owned_dir(dir: &Path) {
    use std::os::unix::fs::MetadataExt;
    if let Ok(meta) = fs::symlink_metadata(dir)
        && meta.is_dir()
        && meta.uid() == unsafe { libc::geteuid() }
    {
        let _ = fs::remove_dir_all(dir);
    }
}

/// Removes what an interrupted preparation left behind. A finished one, failed
/// or not, removes its own directory.
pub(super) fn remove_preparation_leftovers(controller_dir: &Path) {
    if let Ok(dir) = prep_instance_dir(controller_dir) {
        remove_owned_dir(&dir);
    }
}

/// The preparation VM's sockets and disks, removed on every return: what is
/// kept is published in the controller directory.
struct PreparationScratch(PathBuf);

impl Drop for PreparationScratch {
    fn drop(&mut self) {
        remove_owned_dir(&self.0);
    }
}

/// The guest script: install the pinned Nix into the empty store, then resolve
/// the project and print its environment as `nix print-dev-env --json` does.
fn preparation_script(provider: PreparedProvider, project_root: &Path) -> String {
    let project = project_root.to_string_lossy().replace('\'', "'\\''");
    let resolve = match provider {
        // The command native `up` runs.
        PreparedProvider::Nix => format!(
            r#""$NIXDIR/bin/nix" print-dev-env '{project}#devShells.aarch64-linux.default' \
  --no-update-lock-file --no-write-lock-file --json > /nix/.devcroft-env.json
"#
        ),
        PreparedProvider::Devbox => devbox_resolution(&project),
    };
    format!(
        r#"set -eu
export HOME=/tmp/prep-home USER=root LOGNAME=root
mkdir -p "$HOME" /nix/store /nix/var/nix
# What the single-user installer does, without its GNU-only `cp` options:
# copy the pinned bootstrap's store paths in and register them.
/bin/busybox cp -a /prep/bootstrap/nix/store/. /nix/store/
NIXDIR=$(/bin/busybox ls -d /nix/store/*-nix-[0-9]* | /bin/busybox grep -v -- '-man$' | /bin/busybox head -n 1)
"$NIXDIR/bin/nix-store" --load-db < /prep/bootstrap/nix/.reginfo
export NIX_SSL_CERT_FILE=/prep/etc/ssl/certs/ca-bundle.crt
export NIX_CONFIG='experimental-features = nix-command flakes
build-users-group =
sandbox = false
filter-syscalls = false
accept-flake-config = false
substituters = https://cache.nixos.org'
{resolve}# Kept beside the store: the runtime VM's keeper adopts it at boot.
/bin/busybox cat /nix/.devcroft-env.json
"#
    )
}

/// `devbox shellenv --pure`, as native `up` captures it: its status is checked
/// before its output is evaluated, and a rewritten lock is a failure. The
/// evaluated environment becomes the document the guest keeper reads, with the
/// profile link replaced by its store path, the copy by the project, and the
/// bootstrap Nix taken off `PATH`.
/// `project` is already escaped for single quotes.
fn devbox_resolution(project: &str) -> String {
    format!(
        r#"SRC='{project}'
WORK=/tmp/devbox-project
mkdir -p "$WORK"
/bin/busybox cp "$SRC/devbox.json" "$WORK/"
if [ -f "$SRC/devbox.lock" ]; then /bin/busybox cp "$SRC/devbox.lock" "$WORK/"; fi
cd "$WORK"
"$NIXDIR/bin/nix-store" --realise {DEVBOX_LINUX_ARM64} > /dev/null
export DO_NOT_TRACK=1 SSL_CERT_FILE="$NIX_SSL_CERT_FILE" PATH="$NIXDIR/bin:/bin"
SHELLENV=$({DEVBOX_LINUX_ARM64}/bin/devbox shellenv --pure)
if [ -z "$SHELLENV" ]; then
  echo '`devbox shellenv --pure` printed no environment' >&2
  exit 1
fi
if [ -f "$SRC/devbox.lock" ] && ! /bin/busybox cmp -s "$SRC/devbox.lock" devbox.lock; then
  echo 'devbox resolved packages that devbox.lock does not pin; run `devbox install` and commit the result' >&2
  exit 1
fi
export DEVCROFT_PROFILE=$(/bin/busybox readlink -f .devbox/nix/profile/default)
case "$DEVCROFT_PROFILE" in
  /nix/store/*) ;;
  *) echo "devbox built no profile: $DEVCROFT_PROFILE" >&2; exit 1 ;;
esac
export DEVCROFT_SRC="$SRC"
# A clean base, so that nothing of this script's own reaches the sessions.
/bin/busybox env -i HOME="$HOME" PATH= /bin/sh -c 'eval "$1" && /bin/busybox env -0' \
  devcroft-devbox-capture "$SHELLENV" > /tmp/devbox.env
/bin/busybox tr '\n\000' ' \n' < /tmp/devbox.env | /bin/busybox sed -n 's/^\([A-Za-z_][A-Za-z0-9_]*\)=.*/\1/p' > /tmp/devbox.names
/bin/busybox env -i HOME="$HOME" PATH= NIX_CONFIG="$NIX_CONFIG" DEVCROFT_PROFILE="$DEVCROFT_PROFILE" \
  DEVCROFT_SRC="$DEVCROFT_SRC" DEVCROFT_NIX="$NIXDIR/bin/nix" /bin/sh -c 'eval "$1" && exec "$DEVCROFT_NIX" eval --impure --json --expr "$2"' \
  devcroft-devbox-encode "$SHELLENV" '
    let
      names = builtins.filter (n: builtins.isString n && n != "")
        (builtins.split "\n" (builtins.readFile /tmp/devbox.names));
      fix = builtins.replaceStrings
        [ "/tmp/devbox-project/.devbox/nix/profile/default" "/tmp/devbox-project"
          (dirOf (builtins.getEnv "DEVCROFT_NIX") + ":") ]
        [ (builtins.getEnv "DEVCROFT_PROFILE") (builtins.getEnv "DEVCROFT_SRC") "" ];
    in {{
      variables = builtins.listToAttrs (map (name: {{
        inherit name;
        value = {{ type = "exported"; value = fix (builtins.getEnv name); }};
      }}) names);
    }}' > /nix/.devcroft-env.json
"#
    )
}

/// Prepare (or reuse) the project's store for the current recipe.
pub fn prepare_nix_store(p: &NixPreparation<'_>) -> Result<PreparedStore, VmCliError> {
    super::preparation::requalify_provider_for_linux(
        p.provider.name(),
        p.project_root,
        super::contract::GuestTarget::LinuxArm64,
    )
    .map_err(|e| layered(e.layer(), e.to_string()))?;
    let recipe = recipe(p.provider, p.project_root)?;
    let disk = p
        .controller_dir
        .join(format!("store-{}.img", &recipe[..16]));
    let profile_path = p
        .controller_dir
        .join(format!("store-{}.env.json", &recipe[..16]));
    let sha_path = p
        .controller_dir
        .join(format!("store-{}.sha256", &recipe[..16]));
    if disk.is_file() && profile_path.is_file() {
        let raw = fs::read(&profile_path).map_err(io)?;
        let env = crate::provider::nix::exported_dev_env(&raw)
            .map_err(|e| layered(ErrorLayer::Provider, e.to_string()))?;
        let sha256 = match fs::read_to_string(&sha_path) {
            Ok(s) if s.trim().len() == 64 => s.trim().to_owned(),
            _ => super::sha256::sha256_file_hex(&disk).map_err(io)?,
        };
        return Ok(PreparedStore {
            disk,
            sha256,
            recipe,
            env,
            reused: true,
        });
    }

    let inst = prep_instance_dir(p.controller_dir)?;
    if inst.exists() {
        cleanup_stale_sockets(&inst);
    }
    let endpoints = prepare_instance_layout(p.controller_dir, &inst)
        .map_err(|e| layered(e.layer(), e.to_string()))?;
    let _scratch = PreparationScratch(endpoints.instance_dir.clone());
    let state = endpoints.instance_dir.join("state.img");
    let _ = fs::remove_file(&state);
    create_zeroed_private_disk(&state, 1024 * 1024)?;
    let work = endpoints.instance_dir.join("store.img");
    let _ = fs::remove_file(&work);
    // APFS clones the sparse seed, so this costs no space until Nix writes.
    fs::copy(p.store_seed, &work).map_err(io)?;
    fs::set_permissions(&work, fs::Permissions::from_mode(0o600)).map_err(io)?;

    let exe = std::env::current_exe().map_err(io)?;
    let proxy_socket = endpoints.instance_dir.join("proxy.sock");
    // The exploration profile `policy --render` shows as preparation egress.
    let allow = super::authority::ExplorationProfileV1::default_profile().allowed_registries;
    let (proxy_pid, _port, token) = crate::proxy::spawn_at(
        &exe,
        &proxy_socket,
        &endpoints.controller_dir.join("prep-proxy.log"),
        &allow,
        &[],
        |_| Ok(()),
    )
    .map_err(|e| {
        layered(
            ErrorLayer::Backend,
            format!("starting preparation egress proxy: {e}"),
        )
    })?;
    drop(zeroize::Zeroizing::new(token));
    let proxy = HostProcessIdentity {
        pid: proxy_pid as u32,
        start_time_ns: super::launcher::capture_start_time_ns(proxy_pid as u32).unwrap_or(0),
    };

    let result = run_preparation(p, &endpoints, &state, &work, &proxy_socket);
    terminate_owned_helper_group(&proxy, Duration::from_secs(1));
    cleanup_stale_sockets(&endpoints.instance_dir);
    let raw = result?;
    let env = crate::provider::nix::exported_dev_env(&raw)
        .map_err(|e| layered(ErrorLayer::Provider, e.to_string()))?;
    // Publish: the store becomes this project's read-only artifact for this
    // recipe, beside the environment captured with it.
    fs::write(&profile_path, &raw).map_err(io)?;
    fs::rename(&work, &disk).map_err(io)?;
    fs::set_permissions(&disk, fs::Permissions::from_mode(0o400)).map_err(io)?;
    let sha256 = super::sha256::sha256_file_hex(&disk).map_err(io)?;
    fs::write(&sha_path, &sha256).map_err(io)?;
    Ok(PreparedStore {
        disk,
        sha256,
        recipe,
        env,
        reused: false,
    })
}

fn run_preparation(
    p: &NixPreparation<'_>,
    endpoints: &super::launcher::VmEndpointPaths,
    state: &Path,
    work: &Path,
    proxy_socket: &Path,
) -> Result<Vec<u8>, VmCliError> {
    let launch = HelperLaunchFileV1 {
        schema: 1,
        kernel: p.kernel.clone(),
        initramfs: p.initramfs.clone(),
        runtime: p.runtime.clone(),
        workload: Some(p.preparation_image.clone()),
        data: Some(work.to_path_buf()),
        state: state.to_path_buf(),
        instance_dir: endpoints.instance_dir.clone(),
        proxy_socket: Some(proxy_socket.to_path_buf()),
        shares: vec![HelperShare {
            role: ShareRole::Workspace,
            host_path: p.project_root.to_path_buf(),
        }],
        protect: p.protect.to_vec(),
        store: Some(StoreMode::Prep),
        vcpus: 2,
        memory_mib: 2048,
    };
    let launch_path = write_private_launch_record(
        &endpoints.controller_dir,
        &endpoints.instance_dir,
        "prep-launch.json",
        &launch,
    )
    .map_err(|e| layered(e.layer(), e.to_string()))?;
    let log = endpoints.controller_dir.join("prep-helper.log");
    let helper = spawn_detached_helper(
        p.helper,
        &[OsStr::new("run"), launch_path.as_os_str()],
        &log,
    )
    .map_err(|e| layered(e.layer(), e.to_string()))?;

    let outcome = drive(p, endpoints, &helper, &log);
    // Always stop the preparation VM; an orderly stop unmounts the store.
    let nonce = random_hex(32);
    let _ = send_live_shutdown(&endpoints.control_socket, &nonce, Duration::from_secs(10));
    let deadline = Instant::now() + Duration::from_secs(10);
    while is_owned_helper_alive(&helper) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    let clean = !is_owned_helper_alive(&helper);
    if !clean {
        terminate_owned_helper_group(&helper, Duration::from_secs(2));
    }
    let raw = outcome?;
    if !clean {
        return Err(layered(
            ErrorLayer::Backend,
            "the preparation VM did not stop cleanly, so its store disk is not published",
        ));
    }
    Ok(raw)
}

fn drive(
    p: &NixPreparation<'_>,
    endpoints: &super::launcher::VmEndpointPaths,
    helper: &HostProcessIdentity,
    log: &Path,
) -> Result<Vec<u8>, VmCliError> {
    let deadline = Instant::now() + READY_TIMEOUT;
    loop {
        if !is_owned_helper_alive(helper) {
            return Err(layered(
                ErrorLayer::Backend,
                format!(
                    "preparation VM exited before it was ready:\n{}",
                    log_tail(log, 20)
                ),
            ));
        }
        if probe_live_control(&endpoints.control_socket, Duration::from_secs(2)).is_ok()
            && VmKeeperClient::new(&endpoints.keeper_socket, Duration::from_secs(2))
                .query()
                .is_ok()
        {
            break;
        }
        if Instant::now() >= deadline {
            return Err(layered(
                ErrorLayer::Keeper,
                format!(
                    "preparation VM was not ready in time:\n{}",
                    log_tail(log, 20)
                ),
            ));
        }
        thread::sleep(Duration::from_millis(50));
    }

    let mut env = BTreeMap::new();
    for (k, v) in crate::proxy::client_env(VM_GUEST_EGRESS_PROXY_PORT, "") {
        env.insert(k, v);
    }
    let client = VmKeeperClient::new(&endpoints.keeper_socket, PREPARATION_TIMEOUT);
    let mut session = client
        .open_session(SpawnRequest {
            cmd: "/bin/sh".to_owned(),
            args: vec![
                "-c".to_owned(),
                preparation_script(p.provider, p.project_root),
            ],
            cwd: p.project_root.to_string_lossy().into_owned(),
            env,
            unset_env: Vec::new(),
            temp_env: Vec::new(),
            pty: None,
        })
        .map_err(|e| layered(e.layer(), e.to_string()))?;
    session
        .close_stdin()
        .map_err(|e| layered(e.layer(), e.to_string()))?;
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let started = Instant::now();
    let exit = loop {
        if started.elapsed() > PREPARATION_TIMEOUT {
            return Err(layered(
                ErrorLayer::Provider,
                format!(
                    "{} preparation exceeded the accepted 600-second cold-preparation limit",
                    p.provider.name()
                ),
            ));
        }
        match session
            .read_frame()
            .map_err(|e| layered(e.layer(), e.to_string()))?
        {
            Frame::Stdout(b) => {
                if stdout.len() + b.len() > MAX_PROFILE_BYTES {
                    return Err(layered(
                        ErrorLayer::Provider,
                        "the captured environment is too large",
                    ));
                }
                stdout.extend_from_slice(&b);
            }
            Frame::Stderr(b) => {
                stderr.extend_from_slice(&b);
                if stderr.len() > 64 * 1024 {
                    stderr.drain(..stderr.len() - 64 * 1024);
                }
            }
            Frame::Exit(st) => break st,
            _ => {}
        }
    };
    if exit.code != Some(0) {
        return Err(layered(
            ErrorLayer::Provider,
            format!(
                "{} preparation for `{}` failed ({exit:?}):\n{}",
                p.provider.name(),
                p.sandbox_name,
                String::from_utf8_lossy(&stderr)
            ),
        ));
    }
    Ok(stdout)
}

/// Variables native `up` sets for itself rather than taking from the dev
/// shell: the sandbox's own HOME and scratch, and builder bookkeeping.
const NATIVE_OWNED: [&str; 13] = [
    "HOME",
    "TMPDIR",
    "TMP",
    "TEMP",
    "TEMPDIR",
    "PWD",
    "OLDPWD",
    "SHLVL",
    "NIX_BUILD_TOP",
    // The build sandbox's, dropped by `nix develop` too. With
    // NIX_ENFORCE_PURITY left set, nixpkgs' compiler wrappers fail for want
    // of NIX_BUILD_TOP, and would refuse libraries in the project.
    "NIX_ENFORCE_PURITY",
    "NIX_LOG_FD",
    "TERM",
    "TZ",
];

/// The provider environment a VM session receives.
pub fn session_provider_env(env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    env.iter()
        .filter(|(k, _)| !NATIVE_OWNED.contains(&k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sessions_keep_their_own_home_and_scratch() {
        let env = BTreeMap::from([
            ("PATH".to_owned(), "/nix/store/x-gcc/bin".to_owned()),
            (
                "NIX_BUILD_TOP".to_owned(),
                "/nix/var/nix/builds/x".to_owned(),
            ),
            ("NIX_ENFORCE_PURITY".to_owned(), "1".to_owned()),
            ("HOME".to_owned(), "/homeless-shelter".to_owned()),
            ("TMPDIR".to_owned(), "/build".to_owned()),
            ("CC".to_owned(), "gcc".to_owned()),
        ]);
        let session = session_provider_env(&env);
        assert_eq!(
            session.get("PATH").map(String::as_str),
            Some("/nix/store/x-gcc/bin")
        );
        assert_eq!(session.get("CC").map(String::as_str), Some("gcc"));
        assert!(!session.contains_key("HOME"));
        assert!(!session.contains_key("TMPDIR"));
        // Both or neither: a purity check without its build directory fails.
        assert!(!session.contains_key("NIX_BUILD_TOP"));
        assert!(!session.contains_key("NIX_ENFORCE_PURITY"));
    }

    #[test]
    fn preparation_scratch_is_removed_but_a_planted_symlink_target_is_not() {
        let base = std::env::temp_dir().join(format!("dc-vm-scratch-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let (scratch, victim) = (base.join("scratch"), base.join("victim"));
        for dir in [&scratch, &victim] {
            fs::create_dir_all(dir).unwrap();
            fs::write(dir.join("store.img"), b"x").unwrap();
        }
        drop(PreparationScratch(scratch.clone()));
        assert!(!scratch.exists());

        std::os::unix::fs::symlink(&victim, &scratch).unwrap();
        remove_owned_dir(&scratch);
        assert!(victim.join("store.img").exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn the_preparation_script_names_the_dev_shell_in_full() {
        let script = preparation_script(PreparedProvider::Nix, Path::new("/Users/me/it's here"));
        assert!(script.contains("#devShells.aarch64-linux.default"));
        assert!(script.contains("'/Users/me/it'\\''s here#devShells"));
        assert!(script.contains("--no-update-lock-file"));
    }

    #[test]
    fn devbox_runs_on_a_copy_and_never_in_the_shared_project() {
        let script = preparation_script(PreparedProvider::Devbox, Path::new("/Users/me/it's here"));
        assert!(script.contains("SRC='/Users/me/it'\\''s here'"));
        let run = script.find("shellenv --pure").unwrap();
        assert!(script.find("cd \"$WORK\"").unwrap() < run);
        assert!(!script.contains("print-dev-env"));
    }
}
