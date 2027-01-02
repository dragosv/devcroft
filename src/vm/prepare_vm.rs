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
    ReadyLimit, VM_GUEST_EGRESS_PROXY_PORT, VmCliError, cleanup_stale_sockets,
    create_zeroed_private_disk, log_tail, probe_live_control, random_hex, send_live_shutdown,
    terminate_owned_helper_group, verify_artifact_file,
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
use crate::provider::ProviderKind;

/// The accepted cold-preparation threshold (`fixtures/no-go-thresholds.json`).
const PREPARATION_TIMEOUT: Duration = Duration::from_secs(600);
const MAX_PROFILE_BYTES: usize = 32 * 1024 * 1024;

/// The Linux devbox a preparation VM runs: `devbox` at nixpkgs
/// 0e251e24a4f24e036a084b6b4b2d2491af4167f4, fetched from cache.nixos.org,
/// whose signature Nix checks.
const DEVBOX_LINUX_ARM64: &str = "/nix/store/s7wm5m22a393yax3sfsb5zpx5i0fgyhn-devbox-0.17.5";

/// The Linux devenv, from the same revision and cache.
const DEVENV_LINUX_ARM64: &str = "/nix/store/m2baalxr0lijdljn4rigjv9mdsr240m1-devenv-2.2.1";

/// The Linux Flox. cache.nixos.org does not serve its own 24 paths, so the
/// preparation image holds them, pinned by hash (`fixtures/flox-aarch64.json`).
const FLOX_LINUX_ARM64: &str = "/nix/store/yp5k2wcvqq2vwxysms8rdm508nhnsjv7-flox-1.14.1-gaad7ad2";
const FLOX_SYSTEM: &str = "aarch64-linux";

/// What lets an ordinary Linux binary run in a guest that has no glibc of its
/// own, from the same revision and cache: glibc, libstdc++ and libgcc, and
/// nix-ld, which stands at `/lib/ld-linux-aarch64.so.1` and finds them.
const GLIBC_LINUX_ARM64: &str = "/nix/store/f8q4w2hbjvwy7qqwpnvbf5f4qwyww6cp-glibc-2.42-67";
const GCC_LIB_LINUX_ARM64: &str = "/nix/store/ylzalvsf8nxhidm1p72k6ckxckpj1wd3-gcc-15.3.0-lib";
const NIX_LD_LINUX_ARM64: &str = "/nix/store/rl0qlsr17kai5mk1qq1kfgjnml2x7q28-nix-ld-2.0.6";
/// Evaluates pixi's hook, which is bash, and prints Flox's environment.
const BASH_LINUX_ARM64: &str = "/nix/store/3kaakrwd1jia637aa3cpj3lkgfxwg3k3-bash-5.3p15";

/// The guest's platform, as mise and as conda name it.
const MISE_TARGET: &str = "linux-arm64";
const CONDA_TARGET: &str = "linux-aarch64";

/// The providers a preparation VM can resolve for the guest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreparedProvider {
    Nix,
    Flox,
    Devbox,
    Devenv,
    Mise,
    Pixi,
}

impl PreparedProvider {
    pub fn from_name(provider: &str) -> Option<Self> {
        ProviderKind::from_name(provider).ok().and_then(Self::of)
    }

    /// Exhaustive on purpose: a provider native `up` accepts can't be added
    /// without deciding here whether VM mode prepares it or refuses it.
    const fn of(kind: ProviderKind) -> Option<Self> {
        match kind {
            ProviderKind::Nix => Some(Self::Nix),
            ProviderKind::Flox => Some(Self::Flox),
            ProviderKind::Devbox => Some(Self::Devbox),
            ProviderKind::Devenv => Some(Self::Devenv),
            ProviderKind::Mise => Some(Self::Mise),
            ProviderKind::Pixi => Some(Self::Pixi),
            #[cfg(feature = "research-swift-provider")]
            ProviderKind::Swift => None,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Nix => "nix",
            Self::Flox => "flox",
            Self::Devbox => "devbox",
            Self::Devenv => "devenv",
            Self::Mise => "mise",
            Self::Pixi => "pixi",
        }
    }

    /// What `up` and `status` call the project's definition.
    pub const fn definition(self) -> &'static str {
        match self {
            Self::Nix => "nix flake",
            Self::Flox => "flox",
            Self::Devbox => "devbox",
            Self::Devenv => "devenv",
            // Pinned by URL and checksum, not by closure: the weaker label
            // these two carry natively.
            Self::Mise => "mise (artifact)",
            Self::Pixi => "pixi (artifact)",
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
    pub store_seed_sha256: &'a str,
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
        PreparedProvider::Flox
        | PreparedProvider::Devbox
        | PreparedProvider::Mise
        | PreparedProvider::Pixi => String::new(),
        PreparedProvider::Nix | PreparedProvider::Devenv => nix_sources_digest(p.project_root)?,
    };
    let recipe = match p.provider {
        PreparedProvider::Nix => crate::provider::nix::flake_fingerprint(p.project_root)
            .map(|f| format!("nix:aarch64-linux:{sources}:{f}")),
        PreparedProvider::Flox => crate::provider::flox::manifest_fingerprint(p.project_root)
            .map(|f| format!("flox:1:{FLOX_SYSTEM}:{FLOX_LINUX_ARM64}:{f}")),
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
        PreparedProvider::Mise => crate::provider::mise::fingerprint(p.project_root).map(|f| {
            format!(
                "mise:1:{MISE_TARGET}:{}:{f}",
                crate::provider::mise::QUALIFIED_VERSION
            )
        }),
        PreparedProvider::Pixi => crate::provider::pixi::fingerprint(p.project_root).map(|f| {
            format!(
                "pixi:1:{CONDA_TARGET}:{}:{f}",
                crate::provider::pixi::QUALIFIED_VERSION
            )
        }),
    }
    .map_err(|e| layered(ErrorLayer::Provider, e.to_string()))?;
    // A store prepared before this has no record of its closure's shell.
    let recipe = match p.provider {
        PreparedProvider::Mise | PreparedProvider::Pixi => recipe,
        _ => format!("{recipe}:shell-1"),
    };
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
) -> Result<String, VmCliError> {
    let project = single_quoted(project_root);
    let provider_error =
        |e: crate::provider::ProviderError| layered(ErrorLayer::Provider, e.to_string());
    let resolve = match provider {
        // The command native `up` runs.
        PreparedProvider::Nix => format!(
            r#""$NIXDIR/bin/nix" print-dev-env {project}'#devShells.aarch64-linux.default' \
  --no-update-lock-file --no-write-lock-file --json > /nix/.devcroft-env.json
"#
        ),
        PreparedProvider::Flox => flox_resolution(
            &project,
            &crate::provider::flox::guest_install(project_root, FLOX_SYSTEM)
                .map_err(provider_error)?,
        ),
        PreparedProvider::Devbox => devbox_resolution(&project),
        PreparedProvider::Devenv => devenv_resolution(&project, home, temp),
        PreparedProvider::Mise => mise_resolution(
            &project,
            &crate::provider::mise::guest_install(project_root, MISE_TARGET)
                .map_err(provider_error)?,
        ),
        PreparedProvider::Pixi => pixi_resolution(
            &project,
            &crate::provider::pixi::guest_install(project_root, CONDA_TARGET)
                .map_err(provider_error)?,
        ),
    };
    let closure_shell = match provider {
        PreparedProvider::Mise | PreparedProvider::Pixi => "",
        _ => CLOSURE_SHELL,
    };
    Ok(format!(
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
{resolve}{closure_shell}# Kept beside the store: the runtime VM's keeper adopts it at boot.
/bin/busybox cat /nix/.devcroft-env.json
"#
    ))
}

/// Records the shell the environment's closure already depends on, for an
/// environment with none on its `PATH`: `crate::shell`'s closure tier, run where
/// the guest's Nix database is. The store entries `PATH` reaches, and those its
/// parents reach, are asked for their requisites; the first of those, sorted,
/// with a `bin/sh` is the one. None is not an error: devcroft's own follows.
const CLOSURE_SHELL: &str = r#"DIRS=$("$NIXDIR/bin/nix" eval --impure --raw --expr \
  '(builtins.fromJSON (builtins.readFile /nix/.devcroft-env.json)).variables.PATH.value or ""')
printf '%s\n' "$DIRS" | /bin/busybox tr ':' '\n' | while read -r dir; do
  [ -n "$dir" ] || continue
  dir=${dir%/}
  for entry in "$dir" "${dir%/*}"; do
    real=$(/bin/busybox readlink -f "$entry") || continue
    case "$real" in
      /nix/store/*) real=${real#/nix/store/}; echo "/nix/store/${real%%/*}" ;;
    esac
  done
done | /bin/busybox sort -u | while read -r root; do
  "$NIXDIR/bin/nix-store" --query --requisites "$root" 2> /dev/null < /dev/null || true
done | LC_ALL=C /bin/busybox sort -u | while read -r entry; do
  if [ -f "$entry/bin/sh" ] && [ -x "$entry/bin/sh" ]; then
    echo "$entry/bin/sh"
    break
  fi
done > /nix/.devcroft-shell
"#;

/// What the preparation reads on its stdin: for Flox, the manifest and then the
/// lock, which can be longer than one argument may be.
fn preparation_input(
    provider: PreparedProvider,
    project_root: &Path,
) -> Result<Vec<u8>, VmCliError> {
    if provider != PreparedProvider::Flox {
        return Ok(Vec::new());
    }
    crate::provider::flox::guest_install(project_root, FLOX_SYSTEM)
        .map(|i| (i.manifest + &i.lock).into_bytes())
        .map_err(|e| layered(ErrorLayer::Provider, e.to_string()))
}

/// `flox activate`, as native `up` captures it, on a copy of the environment
/// without its hook. Every locked output is fetched first, so a package that
/// cache.nixos.org does not serve is named instead of built from source. Flox's
/// links to the built environment become its store path.
fn flox_resolution(project: &str, install: &crate::provider::flox::GuestInstall) -> String {
    let encode = encode_environment(r#"[ ":/bin/." ]"#, r#"[ "" ]"#, &[]);
    let quote = |text: &str| single_quoted(Path::new(text));
    let pointer = quote(&install.pointer);
    let services: String = install
        .services
        .iter()
        .map(|s| format!("printf '%s\\n' {} >> /tmp/devcroft.services\n", quote(s)))
        .collect();
    let split = install.manifest.len();
    let rest = split + 1;
    format!(
        r#"SRC={project}
PROFILE=
WORK=/tmp/devcroft-project
mkdir -p "$WORK/.flox/env" /tmp/flox-home
/bin/busybox cat > /tmp/devcroft.input
/bin/busybox head -c {split} /tmp/devcroft.input > "$WORK/.flox/env/manifest.toml"
/bin/busybox tail -c +{rest} /tmp/devcroft.input > /tmp/devcroft.lock
/bin/busybox cp /tmp/devcroft.lock "$WORK/.flox/env/manifest.lock"
printf '%s' {pointer} > "$WORK/.flox/env.json"
: > /tmp/devcroft.services
{services}# Nix creates directories in a cache it opens, and the image is read-only.
mkdir -p /tmp/flox-cache
/bin/busybox ln -s /prep/flox/* /tmp/flox-cache/
"$NIXDIR/bin/nix-store" --realise {BASH_LINUX_ARM64} {FLOX_LINUX_ARM64} \
  --option extra-substituters 'file:///tmp/flox-cache?trusted=true' > /dev/null
"$NIXDIR/bin/nix" eval --impure --raw --expr '
  let
    lock = builtins.fromJSON (builtins.readFile /tmp/devcroft.lock);
    here = builtins.filter (p: (p.system or "") == "{FLOX_SYSTEM}") lock.packages;
    # The outputs Flox installs (getSpecifiedOutputs in its buildenv.nix).
    chosen = p:
      let
        all = builtins.attrNames (p.outputs or {{ }});
        wanted = lock.manifest.install.${{p.install_id}}.outputs or null;
        default = p.outputs_to_install or p.outputs-to-install or all;
      in
        if !(lock.manifest ? schema-version) then builtins.filter (o: o != "stubs") all
        else if wanted == "all" then all
        else if wanted != null then wanted
        else if default != null then default else all;
    paths = p: map (o: p.outputs.${{o}}) (chosen p)
      ++ (if p ? store-path then [ p.store-path ] else [ ]);
    lines = of: builtins.concatStringsSep "" (builtins.concatMap
      (p: map (path: "${{p.install_id}} ${{path}}\n") (of p)) here);
  in lines paths + "--\n" + lines (p: builtins.attrValues (p.outputs or {{ }}))' > /tmp/devcroft.outputs
/bin/busybox sed '/^--$/,$d' /tmp/devcroft.outputs > /tmp/devcroft.packages
if ! /bin/busybox cut -d' ' -f2 /tmp/devcroft.packages \
  | /bin/busybox xargs -r "$NIXDIR/bin/nix-store" --realise > /dev/null; then
  while read -r id path; do
    "$NIXDIR/bin/nix-store" --realise "$path" > /dev/null 2>&1 < /dev/null ||
      echo "flox package \`$id\` could not be fetched from cache.nixos.org ($path)" >&2
  done < /tmp/devcroft.packages
  echo 'VM mode does not build Flox packages or fetch them from FloxHub' >&2
  exit 1
fi
# This Flox checks that every output exists, and builds from source when one
# does not, though it installs only those above. An empty directory stands in
# for the others (debug symbols, mostly) until it has finished.
/bin/busybox sed '1,/^--$/d' /tmp/devcroft.outputs | while read -r id path; do
  if [ ! -e "$path" ]; then
    mkdir "$path"
    echo "$path"
  fi
done > /tmp/devcroft.stand-ins
cd "$WORK"
# Given no certificates, Flox uses and exports its own, which the runtime VM has.
/bin/busybox env -i HOME=/tmp/flox-home PATH=/bin/. USER=root NIX_CONFIG="$NIX_CONFIG" \
  HTTPS_PROXY="$HTTPS_PROXY" HTTP_PROXY="$HTTP_PROXY" FLOX_DISABLE_METRICS=true \
  {FLOX_LINUX_ARM64}/bin/flox activate -- {BASH_LINUX_ARM64}/bin/bash -c '
    unset HOME USER NIX_CONFIG HTTPS_PROXY HTTP_PROXY \
      FLOX_DISABLE_METRICS FLOX_CONFIG_DIR _FLOX_HOOK_DIFF PWD OLDPWD SHLVL
    export -p' > /tmp/devcroft.exports < /dev/null
/bin/busybox xargs -r /bin/busybox rmdir < /tmp/devcroft.stand-ins
SAME=$("$NIXDIR/bin/nix" eval --impure --raw --expr '
  let
    pins = file: map (p: {{
      id = p.install_id or null; system = p.system or null; outputs = p.outputs or null;
      derivation = p.derivation or null; url = p.locked_url or null;
    }}) (builtins.fromJSON (builtins.readFile file)).packages;
  in if pins /tmp/devcroft.lock == pins /tmp/devcroft-project/.flox/env/manifest.lock
    then "yes" else "no"')
if [ "$SAME" != yes ]; then
  echo 'flox resolved packages that manifest.lock does not pin; run `flox list` and commit the result' >&2
  exit 1
fi
for link in "$WORK"/.flox/run/*; do
  target=$(/bin/busybox readlink -f "$link")
  case "$target" in
    /nix/store/*) /bin/busybox sed -i "s|$link|$target|g" /tmp/devcroft.exports ;;
    *) echo "flox built no environment: $target" >&2; exit 1 ;;
  esac
done
CAPTURED=$(/bin/busybox cat /tmp/devcroft.exports)
CAPTURE_SHELL={BASH_LINUX_ARM64}/bin/bash
{encode}"#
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

/// Puts the loader and libraries an ordinary Linux binary needs where the guest
/// keeper's links name them (`link_foreign_loader`).
fn foreign_loader() -> String {
    format!(
        r#""$NIXDIR/bin/nix-store" --realise {GLIBC_LINUX_ARM64} {GCC_LIB_LINUX_ARM64} {NIX_LD_LINUX_ARM64} > /dev/null
mkdir -p /nix/artifacts/host/lib
/bin/busybox ln -s {NIX_LD_LINUX_ARM64}/bin/nix-ld /nix/artifacts/host/loader
/bin/busybox ln -s {GLIBC_LINUX_ARM64}/lib/ld-linux-aarch64.so.1 /nix/artifacts/host/lib/ld.so
for lib in {GCC_LIB_LINUX_ARM64}/lib/lib*.so*; do
  /bin/busybox ln -s "$lib" /nix/artifacts/host/lib/
done
"#
    )
}

/// `mise install --locked` and `mise env --json`, with the derived tools-only
/// configuration native `up` installs from. It installs on the store disk, at
/// the path the runtime VM sees it. Nothing of mise's own environment is kept
/// but the installed tools' `PATH`, as natively.
fn mise_resolution(project: &str, install: &crate::provider::mise::GuestInstall) -> String {
    let loader = foreign_loader();
    let quote = |text: &str| single_quoted(Path::new(text));
    let config = quote(&install.config);
    let activation = quote(&install.activation);
    let sidecars: String = install
        .sidecars
        .iter()
        .map(|dir| {
            let dir = single_quoted(dir);
            format!(
                "mkdir -p \"$OBJECT\"/{dir}\n/bin/busybox cp -r \"$SRC\"/{dir}/. \"$OBJECT\"/{dir}/\n"
            )
        })
        .collect();
    let encode = encode_environment("[ ]", "[ ]", &[]);
    format!(
        r#"SRC={project}
PROFILE=
{loader}OBJECT=/nix/artifacts/mise
for dir in home data/installs system-installs config state cache system-config system-data tmp; do
  mkdir -p "$OBJECT/$dir"
done
printf '%s' {config} > "$OBJECT/mise.toml"
/bin/busybox cp "$SRC/mise.lock" "$OBJECT/mise.lock"
{sidecars}: > "$OBJECT/empty.toml"
cd "$OBJECT"
# The environment of a native confined install (`provider::mise`). This mise is
# the static musl build, and the guest's tools are the glibc ones.
run_mise() {{
  /bin/busybox env -i PATH=/bin HOME="$OBJECT/home" TMPDIR="$OBJECT/tmp" \
    MISE_DATA_DIR="$OBJECT/data" MISE_INSTALLS_DIR="$OBJECT/data/installs" \
    MISE_SYSTEM_INSTALLS_DIR="$OBJECT/system-installs" MISE_CONFIG_DIR="$OBJECT/config" \
    MISE_STATE_DIR="$OBJECT/state" MISE_CACHE_DIR="$OBJECT/cache" \
    MISE_SYSTEM_CONFIG_DIR="$OBJECT/system-config" MISE_SYSTEM_DATA_DIR="$OBJECT/system-data" \
    MISE_TMP_DIR="$OBJECT/tmp" MISE_GLOBAL_CONFIG_FILE="$OBJECT/empty.toml" \
    MISE_SYSTEM_CONFIG_FILE="$OBJECT/empty.toml" MISE_CEILING_PATHS=/nix/artifacts \
    MISE_TRUSTED_CONFIG_PATHS="$OBJECT" MISE_LOCKED=1 MISE_LOCKED_REQUIRE_CHECKSUM=1 \
    MISE_USE_VERSIONS_HOST=0 MISE_COLOR=0 MISE_YES=1 MISE_NODE_NPM_SHIM=false MISE_LIBC=glibc \
    MISE_PYTHON_GITHUB_ATTESTATIONS=false MISE_GITHUB_GITHUB_ATTESTATIONS=false \
    MISE_GITHUB_SLSA=false MISE_AQUA_GITHUB_ATTESTATIONS=false MISE_AQUA_SLSA=false \
    MISE_AQUA_COSIGN=false MISE_AQUA_MINISIGN=false \
    HTTPS_PROXY="$HTTPS_PROXY" HTTP_PROXY="$HTTP_PROXY" SSL_CERT_FILE="$NIX_SSL_CERT_FILE" \
    /prep/bin/mise "$@"
}}
run_mise install --locked >&2
run_mise env --json > /tmp/mise.env.json
if ! /bin/busybox cmp -s "$SRC/mise.lock" mise.lock; then
  echo 'locked installation rewrote mise.lock; run `mise lock` and commit the result' >&2
  exit 1
fi
TOOLS=$("$NIXDIR/bin/nix" eval --impure --raw --expr '
  let
    under = "/nix/artifacts/mise/data/installs/";
    keep = p: builtins.isString p
      && builtins.substring 0 (builtins.stringLength under) p == under;
    path = (builtins.fromJSON (builtins.readFile /tmp/mise.env.json)).PATH;
  in builtins.concatStringsSep ":" (builtins.filter keep (builtins.split ":" path))')
if [ -z "$TOOLS" ]; then
  echo 'mise produced no installed tool PATH' >&2
  exit 1
fi
for dir in home cache state tmp; do /bin/busybox rm -rf "$OBJECT/$dir"; done
/bin/busybox chmod -R a+rX "$OBJECT"
: > /tmp/devcroft.services
# Go's toolchain chooser must not fetch a compiler in a locked session.
CAPTURED="export GOTOOLCHAIN=local PATH='$TOOLS'
"{activation}
CAPTURE_SHELL=/bin/sh
{encode}"#
    )
}

/// `pixi install --locked` and `pixi shell-hook`, on a copy of the manifest and
/// lock. The prefix is on the store disk, at the path the runtime VM sees it,
/// because conda writes the prefix into what it installs. pixi leaves an
/// activation script it can't find out of the hook, so the project's own never
/// run here; the packages' do.
fn pixi_resolution(project: &str, install: &crate::provider::pixi::GuestInstall) -> String {
    let loader = foreign_loader();
    let manifest = single_quoted(Path::new(&install.manifest));
    let parent = single_quoted(
        Path::new(&install.manifest)
            .parent()
            .unwrap_or(Path::new("")),
    );
    let environment = single_quoted(Path::new(&install.environment));
    let glibc = crate::provider::pixi::GUEST_GLIBC;
    let config = if install.config {
        "mkdir -p \"$OBJECT/.pixi\"\n/bin/busybox cp \"$SRC/.pixi/config.toml\" \"$OBJECT/.pixi/config.toml\"\n"
    } else {
        ""
    };
    // Everything the hook names beside the prefix is the project's own.
    let encode = encode_environment(
        r#"[ "/nix/artifacts/pixi/.pixi" "/nix/artifacts/pixi/" ":/bin/." "/nix/artifacts/pixi" ]"#,
        r#"[ "/nix/artifacts/pixi/.pixi" (builtins.getEnv "DEVCROFT_SRC" + "/") "" (builtins.getEnv "DEVCROFT_SRC") ]"#,
        &["PIXI_EXE"],
    );
    format!(
        r#"SRC={project}
PROFILE=
{loader}OBJECT=/nix/artifacts/pixi
mkdir -p "$OBJECT"/{parent} "$OBJECT/.state/home" "$OBJECT/.state/tmp" "$OBJECT/.cache"
/bin/busybox cp "$SRC"/{manifest} "$OBJECT"/{manifest}
/bin/busybox cp "$SRC/pixi.lock" "$OBJECT/pixi.lock"
{config}cd "$OBJECT"
run_pixi() {{
  /bin/busybox env -i PATH=/bin/. HOME="$OBJECT/.state/home" TMPDIR="$OBJECT/.state/tmp" \
    PIXI_HOME="$OBJECT/.state/pixi-home" PIXI_CACHE_DIR="$OBJECT/.cache" \
    RATTLER_CACHE_DIR="$OBJECT/.cache" PIXI_NO_CONFIG=true PIXI_COLOR=never \
    PIXI_NO_PROGRESS=true CONDA_OVERRIDE_GLIBC={glibc} \
    HTTPS_PROXY="$HTTPS_PROXY" HTTP_PROXY="$HTTP_PROXY" SSL_CERT_FILE="$NIX_SSL_CERT_FILE" \
    /prep/bin/pixi "$@"
}}
run_pixi install --locked --environment {environment} --manifest-path "$OBJECT"/{manifest} >&2
CAPTURED=$(run_pixi shell-hook --shell bash --as-is --no-completions --change-ps1 false \
  --environment {environment} --manifest-path "$OBJECT"/{manifest})
if [ -z "$CAPTURED" ]; then
  echo '`pixi shell-hook` printed no environment' >&2
  exit 1
fi
/bin/busybox rm -rf "$OBJECT/.cache" "$OBJECT/.state"
/bin/busybox chmod -R a+rX "$OBJECT"
# A prefix with bash and no `sh` still supplies the sandbox's shell.
BIN="$OBJECT/.pixi/envs/"{environment}/bin
if [ ! -e "$BIN/sh" ] && [ -x "$BIN/bash" ]; then
  mkdir -p /nix/artifacts/shell
  /bin/busybox ln -s "$BIN/bash" /nix/artifacts/shell/sh
  CAPTURED="$CAPTURED
export PATH=\"\$PATH:/nix/artifacts/shell\""
fi
: > /tmp/devcroft.services
"$NIXDIR/bin/nix-store" --realise {BASH_LINUX_ARM64} > /dev/null
CAPTURE_SHELL={BASH_LINUX_ARM64}/bin/bash
{encode}"#
    )
}

/// The hosts a preparation reaches beyond the exploration profile: for mise
/// and pixi, those the project's lock names, as a native install. Private and
/// local addresses are refused. Empty for a provider that adds none.
pub fn lock_egress(provider: &str, project_root: &Path) -> Result<Vec<String>, VmCliError> {
    let hosts = match PreparedProvider::from_name(provider) {
        Some(PreparedProvider::Mise) => {
            crate::provider::mise::guest_install(project_root, MISE_TARGET).map(|i| i.hosts)
        }
        Some(PreparedProvider::Pixi) => {
            crate::provider::pixi::guest_install(project_root, CONDA_TARGET).map(|i| i.hosts)
        }
        _ => return Ok(Vec::new()),
    }
    .map_err(|e| layered(ErrorLayer::Provider, e.to_string()))?;
    super::cli_runtime::validate_vm_egress_allow(&hosts)
        .map_err(|e| layered(ErrorLayer::Provider, format!("{provider} lock: {e}")))?;
    Ok(hosts)
}

/// The project scripts a native `up` would run to finish the environment and a
/// preparation leaves out.
pub(super) fn skipped_scripts(
    provider: PreparedProvider,
    project_root: &Path,
) -> Result<Option<&'static str>, VmCliError> {
    let skipped = match provider {
        PreparedProvider::Nix => Ok(None),
        PreparedProvider::Flox => crate::provider::flox::guest_install(project_root, FLOX_SYSTEM)
            .map(|i| i.has_hook.then_some("`[hook] on-activate`")),
        PreparedProvider::Devbox => crate::provider::devbox::declares_init_hook(project_root)
            .map(|declared| declared.then_some("`shell.init_hook`")),
        PreparedProvider::Devenv => Ok(Some("`enterShell`")),
        PreparedProvider::Mise => crate::provider::mise::guest_install(project_root, MISE_TARGET)
            .map(|i| i.sources_scripts.then_some("the `[env] _.source` scripts")),
        PreparedProvider::Pixi => crate::provider::pixi::guest_install(project_root, CONDA_TARGET)
            .map(|i| (!i.scripts.is_empty()).then_some("the `[activation] scripts`")),
    };
    skipped.map_err(|e| layered(ErrorLayer::Provider, e.to_string()))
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
    } else if matches!(provider, "mise" | "pixi") {
        // Their own lock checks, for the guest's platform.
        return lock_egress(provider, project_root).map(|_| ());
    } else {
        super::preparation::requalify_provider_for_linux(provider, project_root, target).map(|_| ())
    };
    checked.map_err(|e| layered(e.layer(), e.to_string()))?;
    if provider == "flox" {
        crate::provider::flox::guest_install(project_root, FLOX_SYSTEM)
            .map_err(|e| layered(ErrorLayer::Provider, e.to_string()))?;
    }
    Ok(())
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

    // Only a new preparation uses these, and the seed alone is 6 GiB, so a
    // reused store doesn't pay for hashing them.
    let (store_seed, _) = verify_artifact_file("store_seed", p.store_seed, p.store_seed_sha256)?;
    let (prep_image, _) = verify_artifact_file(
        "preparation_image",
        &p.preparation_image.path,
        &p.preparation_image.sha256,
    )?;
    let p = &NixPreparation {
        store_seed: &store_seed,
        preparation_image: HelperArtifactInput {
            path: prep_image,
            sha256: p.preparation_image.sha256.clone(),
        },
        kernel: p.kernel.clone(),
        initramfs: p.initramfs.clone(),
        runtime: p.runtime.clone(),
        ..*p
    };
    println!(
        "devcroft: preparing the {} environment for aarch64-linux in a preparation VM...",
        p.provider.name()
    );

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
    let mut allow = super::authority::ExplorationProfileV1::default_profile().allowed_registries;
    for host in lock_egress(p.provider.name(), p.project_root)? {
        if !allow.contains(&host) {
            allow.push(host);
        }
    }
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
        listen: Default::default(),
        user: None,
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
    let mut limit = ReadyLimit::before_spawn(&log);
    let helper = spawn_detached_helper(
        p.helper,
        &[OsStr::new("run"), launch_path.as_os_str()],
        &log,
    )
    .map_err(|e| layered(e.layer(), e.to_string()))?;

    let outcome = drive(p, endpoints, &helper, &log, &mut limit);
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
    limit: &mut ReadyLimit,
) -> Result<Vec<u8>, VmCliError> {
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
        if let Some(phase) = limit.exceeded() {
            return Err(layered(
                ErrorLayer::Keeper,
                format!(
                    "preparation VM was not ready in time, while {phase}:\n{}",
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
                preparation_script(p.provider, p.project_root, p.home, p.temp)?,
            ],
            cwd: p.project_root.to_string_lossy().into_owned(),
            env,
            unset_env: Vec::new(),
            temp_env: Vec::new(),
            pty: None,
        })
        .map_err(|e| layered(e.layer(), e.to_string()))?;
    for chunk in preparation_input(p.provider, p.project_root)?.chunks(32 * 1024) {
        session
            .write_stdin(chunk)
            .map_err(|e| layered(e.layer(), e.to_string()))?;
    }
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
        .unwrap()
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
    fn the_flox_script_parses_and_reads_its_input() {
        let sample = Path::new(env!("CARGO_MANIFEST_DIR")).join("samples/flox-clap-sample");
        let (home, temp) = (Path::new("/h"), Path::new("/t"));
        let script = preparation_script(PreparedProvider::Flox, &sample, home, temp).unwrap();
        let parsed = std::process::Command::new("/bin/sh")
            .args(["-n", "-c", &script])
            .output()
            .unwrap();
        assert!(
            parsed.status.success(),
            "{}",
            String::from_utf8_lossy(&parsed.stderr)
        );
        // The hook never enters the preparation, in the manifest or the lock.
        let input =
            String::from_utf8(preparation_input(PreparedProvider::Flox, &sample).unwrap()).unwrap();
        assert!(!input.contains("on-activate") && !script.contains("cargo fetch"));
        assert!(
            skipped_scripts(PreparedProvider::Flox, &sample)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn a_flox_lock_that_lags_its_manifest_is_refused() {
        let root = project("flox-stale", &[]);
        fs::create_dir_all(root.join(".flox/env")).unwrap();
        for (file, text) in [
            (".flox/env.json", r#"{"name": "x", "version": 1}"#),
            (
                ".flox/env/manifest.toml",
                "schema-version = \"1.14.0\"\n[install]\njq.pkg-path = \"jq\"\nnew.pkg-path = \"new\"\n",
            ),
            (
                ".flox/env/manifest.lock",
                r#"{"manifest": {}, "packages": [{"install_id": "jq", "system": "aarch64-linux"}]}"#,
            ),
        ] {
            fs::write(root.join(file), text).unwrap();
        }
        let target = crate::vm::contract::GuestTarget::LinuxArm64;
        let refused = check_provider("flox", &root, target)
            .unwrap_err()
            .to_string();
        assert!(refused.contains("declared but not locked"), "{refused}");
        let _ = fs::remove_dir_all(root);
    }

    /// A project of `files` under a directory named `name`.
    fn project(name: &str, files: &[(&str, &str)]) -> PathBuf {
        let root = std::env::temp_dir().join(format!("dc-vm-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        for (file, text) in files {
            fs::write(root.join(file), text).unwrap();
        }
        root
    }

    fn mise_lock(platform: &str) -> String {
        format!(
            "lockfile_version = 4\n[[tools.\"http:probe\"]]\nversion = \"1.0.0\"\n\
             backend = \"http:probe\"\nspecifiers = [\"1.0.0\"]\n\
             [tools.\"http:probe\".\"platforms.{platform}\"]\n\
             url = \"https://example.com/probe.tar.gz\"\nchecksum = \"sha256:{}\"\n",
            "0".repeat(64)
        )
    }

    const MISE_PROBE: &str = "[tools]\n\"http:probe\" = { version = \"1.0.0\", \
        url = \"https://example.com/probe.tar.gz\" }\n[env]\nA = \"1\"\n\
        _.source = \"setup.sh\"\n";

    #[test]
    fn a_mise_lock_resolves_for_the_guest_and_not_the_host() {
        let target = crate::vm::contract::GuestTarget::LinuxArm64;
        let linux = project(
            "mise-linux",
            &[
                ("mise.toml", MISE_PROBE),
                ("mise.lock", &mise_lock("linux-arm64")),
                ("setup.sh", "exit 1\n"),
            ],
        );
        check_provider("mise", &linux, target).unwrap();
        assert_eq!(lock_egress("mise", &linux).unwrap(), ["example.com"]);
        // The script isn't run, and `up` says so; the plain export stays.
        let script = preparation_script(PreparedProvider::Mise, &linux, &linux, &linux).unwrap();
        assert!(script.contains("export A="));
        assert!(!script.contains("setup.sh"));
        assert!(
            skipped_scripts(PreparedProvider::Mise, &linux)
                .unwrap()
                .is_some()
        );

        let mac = project(
            "mise-mac",
            &[
                ("mise.toml", MISE_PROBE),
                ("mise.lock", &mise_lock("macos-arm64")),
                ("setup.sh", ""),
            ],
        );
        let refused = check_provider("mise", &mac, target)
            .unwrap_err()
            .to_string();
        assert!(refused.contains("linux-arm64"), "{refused}");
        for root in [linux, mac] {
            let _ = fs::remove_dir_all(root);
        }
    }

    #[test]
    fn a_lock_cannot_send_a_preparation_to_a_local_address() {
        let root = project(
            "mise-local",
            &[
                (
                    "mise.toml",
                    &MISE_PROBE.replace("example.com", "169.254.169.254"),
                ),
                (
                    "mise.lock",
                    &mise_lock("linux-arm64").replace("example.com", "169.254.169.254"),
                ),
                ("setup.sh", ""),
            ],
        );
        let refused = lock_egress("mise", &root).unwrap_err().to_string();
        assert!(refused.contains("169.254.169.254"), "{refused}");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_pixi_lock_without_the_guest_platform_is_refused_by_name() {
        let target = crate::vm::contract::GuestTarget::LinuxArm64;
        let sample = Path::new(env!("CARGO_MANIFEST_DIR")).join("samples/pixi-sample");
        let read = |file: &str| fs::read_to_string(sample.join(file)).unwrap();
        let root = project(
            "pixi",
            &[
                ("devcroft.toml", &read("devcroft.toml")),
                ("pixi.toml", &read("pixi.toml")),
                ("pixi.lock", &read("pixi.lock")),
            ],
        );
        check_provider("pixi", &root, target).unwrap();
        assert_eq!(lock_egress("pixi", &root).unwrap(), ["conda.anaconda.org"]);
        fs::write(
            root.join("pixi.lock"),
            read("pixi.lock").replace("linux-aarch64:", "linux-64:"),
        )
        .unwrap();
        let refused = check_provider("pixi", &root, target)
            .unwrap_err()
            .to_string();
        assert!(refused.contains("linux-aarch64"), "{refused}");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn declared_services_are_read_and_their_absence_is_not_an_error() {
        let doc = br#"{"variables": {}, "devcroft": {"services": ["postgresql"]}}"#;
        assert_eq!(declared_services(doc), ["postgresql"]);
        assert!(declared_services(br#"{"variables": {}}"#).is_empty());
    }
}
