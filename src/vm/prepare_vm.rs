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
//! the native profile. devenv runs beside the project for the same reason.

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

/// The Linux devenv, from the same revision and cache.
const DEVENV_LINUX_ARM64: &str = "/nix/store/m2baalxr0lijdljn4rigjv9mdsr240m1-devenv-2.2.1";

/// The providers a preparation VM can resolve for the guest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreparedProvider {
    Nix,
    Devbox,
    Devenv,
}

impl PreparedProvider {
    pub fn from_name(provider: &str) -> Option<Self> {
        match provider {
            "nix" => Some(Self::Nix),
            "devbox" => Some(Self::Devbox),
            "devenv" => Some(Self::Devenv),
            _ => None,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Nix => "nix",
            Self::Devbox => "devbox",
            Self::Devenv => "devenv",
        }
    }

    /// What `up` and `status` call the project's definition.
    pub const fn definition(self) -> &'static str {
        match self {
            Self::Nix => "nix flake",
            Self::Devbox => "devbox",
            Self::Devenv => "devenv",
        }
    }
}

/// Where a preparation boots from and what it may reach.
pub struct NixPreparation<'a> {
    pub provider: PreparedProvider,
    pub sandbox_name: &'a str,
    pub project_root: &'a Path,
    /// The sandbox's own HOME and scratch, where native `up` points devenv's
    /// state and runtime directories.
    pub home: &'a Path,
    pub temp: &'a Path,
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
    /// Services the definition declares, which VM mode doesn't start.
    pub services: Vec<String>,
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
/// A digest of every `.nix` file in the project. A flake or `devenv.nix` can
/// import any of them, and a prepared store is reused while its recipe is
/// unchanged, so the definition files alone would keep a stale environment.
/// Links aren't followed, and generated directories are left out.
fn nix_sources_digest(project_root: &Path) -> Result<String, VmCliError> {
    let mut files = Vec::new();
    let mut dirs = vec![project_root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir).map_err(io)? {
            let entry = entry.map_err(io)?;
            let (kind, name) = (entry.file_type().map_err(io)?, entry.file_name());
            if kind.is_dir() {
                let skipped = [
                    ".git",
                    ".devcroft",
                    ".devenv",
                    ".devbox",
                    "node_modules",
                    "target",
                ];
                if !skipped.iter().any(|s| name == *s) {
                    dirs.push(entry.path());
                }
            } else if kind.is_file() && entry.path().extension().is_some_and(|e| e == "nix") {
                files.push(entry.path());
            }
        }
    }
    files.sort();
    let mut lines = String::new();
    for file in files {
        let digest = super::sha256::sha256_file_hex(&file).map_err(io)?;
        let name = file.strip_prefix(project_root).unwrap_or(&file);
        lines.push_str(&format!("{digest} {name:?}\n"));
    }
    Ok(sha256_hex(lines.as_bytes()))
}

fn recipe(p: &NixPreparation<'_>) -> Result<String, VmCliError> {
    let sources = match p.provider {
        PreparedProvider::Devbox => String::new(),
        PreparedProvider::Nix | PreparedProvider::Devenv => nix_sources_digest(p.project_root)?,
    };
    let recipe = match p.provider {
        PreparedProvider::Nix => crate::provider::nix::flake_fingerprint(p.project_root)
            .map(|f| format!("nix:aarch64-linux:{sources}:{f}")),
        // The number is this script's own version, for a store whose captured
        // document an older one wrote.
        PreparedProvider::Devbox => crate::provider::devbox::locked_fingerprint(p.project_root)
            .map(|f| format!("devbox:2:aarch64-linux:{DEVBOX_LINUX_ARM64}:{f}")),
        PreparedProvider::Devenv => crate::provider::devenv::devenv_fingerprint(p.project_root)
            .map(|f| {
                format!(
                    "devenv:1:aarch64-linux:{DEVENV_LINUX_ARM64}:{}:{}:{sources}:{f}",
                    p.home.display(),
                    p.temp.display()
                )
            }),
    }
    .map_err(|e| layered(ErrorLayer::Provider, e.to_string()))?;
    Ok(sha256_hex(recipe.as_bytes()))
}

/// The services a preparation recorded beside the environment.
fn declared_services(raw: &[u8]) -> Vec<String> {
    serde_json::from_slice::<serde_json::Value>(raw)
        .ok()
        .and_then(|doc| {
            let names = doc.pointer("/devcroft/services")?.as_array()?;
            Some(
                names
                    .iter()
                    .filter_map(|n| n.as_str().map(str::to_owned))
                    .collect(),
            )
        })
        .unwrap_or_default()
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

fn single_quoted(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
}

/// The guest script: install the pinned Nix into the empty store, then resolve
/// the project and print its environment as `nix print-dev-env --json` does.
fn preparation_script(
    provider: PreparedProvider,
    project_root: &Path,
    home: &Path,
    temp: &Path,
) -> String {
    let project = single_quoted(project_root);
    let resolve = match provider {
        // The command native `up` runs.
        PreparedProvider::Nix => format!(
            r#""$NIXDIR/bin/nix" print-dev-env {project}'#devShells.aarch64-linux.default' \
  --no-update-lock-file --no-write-lock-file --json > /nix/.devcroft-env.json
"#
        ),
        PreparedProvider::Devbox => devbox_resolution(&project),
        PreparedProvider::Devenv => devenv_resolution(&project, home, temp),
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
/// profile link becomes its store path, and the bootstrap Nix leaves `PATH`.
fn devbox_resolution(project: &str) -> String {
    let encode = encode_environment(
        r#"[ "/tmp/devcroft-project/.devbox/nix/profile/default" (dirOf (builtins.getEnv "DEVCROFT_NIX") + ":") ]"#,
        r#"[ (builtins.getEnv "DEVCROFT_PROFILE") "" ]"#,
        &[],
    );
    format!(
        r#"SRC={project}
WORK=/tmp/devcroft-project
mkdir -p "$WORK"
/bin/busybox cp "$SRC/devbox.json" "$WORK/"
if [ -f "$SRC/devbox.lock" ]; then /bin/busybox cp "$SRC/devbox.lock" "$WORK/"; fi
cd "$WORK"
"$NIXDIR/bin/nix-store" --realise {DEVBOX_LINUX_ARM64} > /dev/null
export DO_NOT_TRACK=1 SSL_CERT_FILE="$NIX_SSL_CERT_FILE" PATH="$NIXDIR/bin:/bin"
CAPTURED=$({DEVBOX_LINUX_ARM64}/bin/devbox shellenv --pure)
if [ -z "$CAPTURED" ]; then
  echo '`devbox shellenv --pure` printed no environment' >&2
  exit 1
fi
if [ -f "$SRC/devbox.lock" ] && ! /bin/busybox cmp -s "$SRC/devbox.lock" devbox.lock; then
  echo 'devbox resolved packages that devbox.lock does not pin; run `devbox install` and commit the result' >&2
  exit 1
fi
PROFILE=$(/bin/busybox readlink -f .devbox/nix/profile/default)
case "$PROFILE" in
  /nix/store/*) ;;
  *) echo "devbox built no profile: $PROFILE" >&2; exit 1 ;;
esac
# A fresh copy holds only what this lock's plugins declare.
for config in .devbox/virtenv/*/process-compose.yaml; do
  [ -f "$config" ] || continue
  dir=${{config%/*}}
  echo "${{dir##*/}}"
done > /tmp/devcroft.services
CAPTURE_SHELL=/bin/sh
{encode}"#
    )
}

/// `devenv build shell` and `devenv eval processes`, the routes native `up`
/// uses because neither runs `enterShell`. devenv writes `.devenv/` and may
/// rewrite its lock, so it runs in a directory of links to the project's
/// entries with its own copies of the three definition files.
fn devenv_resolution(project: &str, home: &Path, temp: &Path) -> String {
    let encode = encode_environment("[ ]", "[ ]", crate::provider::devenv::BUILDER_VARIABLES);
    let dotfile = single_quoted(&home.join(".devenv"));
    let runtime = single_quoted(&temp.join("run"));
    format!(
        r#"SRC={project}
WORK=/tmp/devcroft-project
PROFILE=
mkdir -p "$WORK"
for entry in "$SRC"/* "$SRC"/.[!.]*; do
  name=${{entry##*/}}
  [ -e "$entry" ] || continue
  case "$name" in
    .devenv*|.devcroft|.git) ;;
    devenv.nix|devenv.yaml|devenv.lock) /bin/busybox cp "$entry" "$WORK/$name" ;;
    *) /bin/busybox ln -s "$entry" "$WORK/$name" ;;
  esac
done
cd "$WORK"
"$NIXDIR/bin/nix-store" --realise {DEVENV_LINUX_ARM64} > /dev/null
export SSL_CERT_FILE="$NIX_SSL_CERT_FILE" PATH="$NIXDIR/bin:/bin"
# devenv's own cache is not a registry preparation may reach.
run_devenv() {{
  {DEVENV_LINUX_ARM64}/bin/devenv --option devenv.dotfile:string {dotfile} \
    --option devenv.runtime:string {runtime} --option cachix.enable:bool false "$@"
}}
BUILT=$(run_devenv build shell)
ARTIFACT=$(printf '%s' "$BUILT" | /bin/busybox sed -n 's|.*"\(/nix/store/[^"]*\)".*|\1|p')
if [ ! -f "$ARTIFACT" ]; then
  echo "\`devenv build shell\` named no environment: $BUILT" >&2
  exit 1
fi
run_devenv eval processes > /tmp/devcroft.processes
"$NIXDIR/bin/nix" eval --impure --raw --expr '
  builtins.concatStringsSep "\n" (builtins.attrNames
    (builtins.fromJSON (builtins.readFile /tmp/devcroft.processes)).processes)' > /tmp/devcroft.services
if ! /bin/busybox cmp -s "$SRC/devenv.lock" devenv.lock; then
  echo 'devenv resolved inputs that devenv.lock does not pin; run `devenv update` and commit the result' >&2
  exit 1
fi
# The dump is bash's own `declare -x` form, after devenv's banner.
CAPTURED=$(/bin/busybox sed -n '/^declare -x /,$p' "$ARTIFACT")
CAPTURE_SHELL=$(/bin/busybox sed -n 's|^declare -x builder="\(/nix/store/[^"]*/bash\)"$|\1|p' "$ARTIFACT")
if [ -z "$CAPTURED" ] || [ ! -x "$CAPTURE_SHELL" ]; then
  echo "devcroft does not recognize the environment in $ARTIFACT" >&2
  exit 1
fi
{encode}"#
    )
}

/// Evaluates `$CAPTURED` in `$CAPTURE_SHELL` from a clean base, so that nothing
/// of the script's own reaches the sessions, and writes the document the guest
/// keeper reads, with `$WORK` replaced by the project. `from` and `to` are Nix
/// lists of further replacements, and `drop` names a provider's builder
/// variables.
fn encode_environment(from: &str, to: &str, drop: &[&str]) -> String {
    let drop = drop
        .iter()
        .map(|name| format!("\"{name}\""))
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        r#"/bin/busybox env -i HOME=/tmp PATH= "$CAPTURE_SHELL" -c 'eval "$1" && /bin/busybox env -0' \
  devcroft-capture "$CAPTURED" > /tmp/devcroft.env
/bin/busybox tr '\n\000' ' \n' < /tmp/devcroft.env | /bin/busybox sed -n 's/^\([A-Za-z_][A-Za-z0-9_]*\)=.*/\1/p' > /tmp/devcroft.names
/bin/busybox env -i HOME=/tmp PATH= DEVCROFT_PROFILE="$PROFILE" DEVCROFT_SRC="$SRC" \
  DEVCROFT_NIX="$NIXDIR/bin/nix" "$CAPTURE_SHELL" -c 'eval "$1" && HOME=/tmp TMPDIR=/tmp exec "$DEVCROFT_NIX" \
    --extra-experimental-features nix-command eval --impure --json --expr "$2"' \
  devcroft-encode "$CAPTURED" '
    let
      lines = file: builtins.filter (n: builtins.isString n && n != "")
        (builtins.split "\n" (builtins.readFile file));
      dropped = [ "_" {drop} ];
      # The build sandbox sets this where a project has no bundle of its own.
      kept = name: !(builtins.elem name dropped) && builtins.getEnv name != "/no-cert-file.crt";
      fix = builtins.replaceStrings
        ({from} ++ [ "/tmp/devcroft-project" ])
        ({to} ++ [ (builtins.getEnv "DEVCROFT_SRC") ]);
    in {{
      variables = builtins.listToAttrs (map (name: {{
        inherit name;
        value = {{ type = "exported"; value = fix (builtins.getEnv name); }};
      }}) (builtins.filter kept (lines /tmp/devcroft.names)));
      devcroft.services = lines /tmp/devcroft.services;
    }}' > /nix/.devcroft-env.json
"#
    )
}

/// Whether VM mode can resolve this project's environment, checked before
/// anything starts: the provider is one a preparation VM runs, and its lock
/// covers the guest (`align-vm-runtime-with-native` 4.4). The bundle's own
/// toolchain is never a substitute for the project's.
pub(super) fn check_provider(
    provider: &str,
    project_root: &Path,
    target: super::contract::GuestTarget,
) -> Result<(), VmCliError> {
    use super::preparation::PreparationError;
    let checked = if provider == "swift" {
        Err(PreparationError::DarwinOnlyProvider(provider.to_owned()))
    } else if PreparedProvider::from_name(provider).is_none() {
        Err(PreparationError::UnsupportedProvider(provider.to_owned()))
    } else {
        super::preparation::requalify_provider_for_linux(provider, project_root, target).map(|_| ())
    };
    checked.map_err(|e| layered(e.layer(), e.to_string()))
}

/// Prepare (or reuse) the project's store for the current recipe.
pub fn prepare_nix_store(p: &NixPreparation<'_>) -> Result<PreparedStore, VmCliError> {
    let recipe = recipe(p)?;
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
            services: declared_services(&raw),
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
        services: declared_services(&raw),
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
                preparation_script(p.provider, p.project_root, p.home, p.temp),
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
        if p.provider == PreparedProvider::Nix
            && String::from_utf8_lossy(&stderr).contains("does not provide attribute")
        {
            return Err(layered(
                ErrorLayer::Provider,
                "flake.nix has no `devShells.aarch64-linux.default`, which VM mode's Linux guest needs; add `aarch64-linux` to its systems",
            ));
        }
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

    fn script(provider: PreparedProvider) -> String {
        preparation_script(
            provider,
            Path::new("/Users/me/it's here"),
            Path::new("/Users/me/it's here/.devcroft/x/home"),
            Path::new("/private/tmp/dc-501/x"),
        )
    }

    #[test]
    fn the_preparation_script_names_the_dev_shell_in_full() {
        let script = script(PreparedProvider::Nix);
        assert!(script.contains("'/Users/me/it'\\''s here''#devShells.aarch64-linux.default'"));
        assert!(script.contains("--no-update-lock-file"));
    }

    #[test]
    fn devbox_and_devenv_never_run_in_the_shared_project() {
        for (provider, command) in [
            (PreparedProvider::Devbox, "shellenv --pure)"),
            (PreparedProvider::Devenv, "$(run_devenv build shell)"),
        ] {
            let script = script(provider);
            assert!(script.contains("SRC='/Users/me/it'\\''s here'\n"));
            let run = script.find(command).unwrap();
            assert!(script.find("cd \"$WORK\"").unwrap() < run, "{provider:?}");
            assert!(!script.contains("print-dev-env"));
        }
    }

    #[test]
    fn devenv_keeps_its_state_in_the_sandbox_and_drops_builder_variables() {
        let script = script(PreparedProvider::Devenv);
        assert!(script.contains("/.devcroft/x/home/.devenv'"));
        assert!(script.contains("'/private/tmp/dc-501/x/run'"));
        assert!(script.contains("\"buildPhase\""));
    }

    #[test]
    fn an_imported_nix_file_changes_the_recipe_and_other_files_do_not() {
        let root = std::env::temp_dir().join(format!("dc-vm-nixsrc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("nix")).unwrap();
        fs::create_dir_all(root.join("target")).unwrap();
        fs::write(root.join("nix/extra.nix"), "{ }").unwrap();
        let first = nix_sources_digest(&root).unwrap();
        fs::write(root.join("main.rs"), "fn main() {}").unwrap();
        fs::write(root.join("target/out.nix"), "{ }").unwrap();
        assert_eq!(nix_sources_digest(&root).unwrap(), first);
        fs::write(root.join("nix/extra.nix"), "{ a = 1; }").unwrap();
        assert_ne!(nix_sources_digest(&root).unwrap(), first);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn declared_services_are_read_and_their_absence_is_not_an_error() {
        let doc = br#"{"variables": {}, "devcroft": {"services": ["postgresql"]}}"#;
        assert_eq!(declared_services(doc), ["postgresql"]);
        assert!(declared_services(br#"{"variables": {}}"#).is_empty());
    }
}
