use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};

pub const REVISION: &str = "6151710f4ea627cf0e5dbce78e4192fb4d64c2e9";
pub const CONTROL_PORT: u32 = 1024;
pub const KEEPER_PORT: u32 = 1025;
pub const SSH_PORT: u32 = 1026;
pub const PROXY_PORT: u32 = 1027;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Artifact {
    pub path: PathBuf,
    pub sha256: String,
}

/// What a shared host directory is for in the guest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ShareRole {
    Workspace,
    Home,
    Temp,
}

impl ShareRole {
    pub fn as_str(self) -> &'static str {
        match self {
            ShareRole::Workspace => "workspace",
            ShareRole::Home => "home",
            ShareRole::Temp => "temp",
        }
    }
}

/// A host directory served to the guest through virtio-fs, mounted in the
/// guest at the same absolute path (`align-vm-runtime-with-native` D6).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Share {
    pub role: ShareRole,
    pub host_path: PathBuf,
}

impl Share {
    pub fn tag(&self) -> String {
        format!("dc-{}", self.role.as_str())
    }
}

/// How the guest mounts a project's Nix store. `Prep`: the workload is the
/// bundle's preparation image and the data disk is the store being filled.
/// `Run`: the workload is the finished store, mounted read-only at `/nix`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StoreMode {
    Prep,
    Run,
}

impl StoreMode {
    pub fn as_str(self) -> &'static str {
        match self {
            StoreMode::Prep => "prep",
            StoreMode::Run => "run",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Protection {
    pub path: PathBuf,
    pub access: ProtectedAccess,
}

/// What the guest may still do with a protected path in the project share.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProtectedAccess {
    None,
    ReadOnly,
}

/// The loopback TCP ports the guest's sessions may listen on and connect to
/// (`[network] ports` and `loopback`).
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Listen {
    #[serde(default)]
    pub any: bool,
    #[serde(default)]
    pub ports: Vec<u16>,
}

impl Listen {
    /// The guest keeper's kernel argument; `None` when nothing is declared.
    pub fn argument(&self) -> Option<String> {
        if self.any {
            return Some("dcports=any".into());
        }
        let ports: Vec<String> = self.ports.iter().map(u16::to_string).collect();
        (!ports.is_empty()).then(|| format!("dcports={}", ports.join(",")))
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Launch {
    pub schema: u32,
    pub kernel: Artifact,
    pub initramfs: Artifact,
    pub runtime: Artifact,
    pub workload: Option<Artifact>,
    pub data: Option<PathBuf>,
    pub state: PathBuf,
    pub instance_dir: PathBuf,
    #[serde(default)]
    pub proxy_socket: Option<PathBuf>,
    #[serde(default)]
    pub shares: Vec<Share>,
    #[serde(default)]
    pub protect: Vec<Protection>,
    #[serde(default)]
    pub store: Option<StoreMode>,
    #[serde(default)]
    pub listen: Listen,
    /// The sandbox's user (`[identity] user`), which the guest keeper becomes
    /// (uid 1000). Absent in a preparation VM, where Nix fills its store as root.
    #[serde(default)]
    pub user: Option<String>,
    pub vcpus: u8,
    pub memory_mib: u32,
}

impl Launch {
    /// Parses and checks the record. The artifacts' digests are the caller's
    /// to check, with [`Launch::verify_artifacts`]: hashing a 6 GiB store takes
    /// seconds, and `run` does it once, under its restriction.
    pub fn read(path: &Path) -> Result<Self, String> {
        let record_path = regular_file(path)?;
        if !path.is_absolute() || path != record_path {
            return Err("config: launch record must use its absolute canonical path".into());
        }
        let record_meta = fs::metadata(&record_path).map_err(|e| e.to_string())?;
        let parent = record_path
            .parent()
            .ok_or("config: launch record has no parent")?;
        let parent_meta = fs::metadata(parent).map_err(|e| e.to_string())?;
        let uid = unsafe { libc::geteuid() };
        if record_meta.uid() != uid
            || record_meta.mode() & 0o077 != 0
            || record_meta.nlink() != 1
            || parent_meta.uid() != uid
            || parent_meta.mode() & 0o077 != 0
        {
            return Err("config: launch record must be private, singly linked and inside an owned private controller directory".into());
        }
        let mut bytes = Vec::new();
        File::open(path)
            .map_err(|e| format!("config: {}: {e}", path.display()))?
            .take(65537)
            .read_to_end(&mut bytes)
            .map_err(|e| format!("config: read: {e}"))?;
        if bytes.len() > 65536 {
            return Err("config: launch record exceeds 64 KiB".into());
        }
        let mut cfg: Self = serde_json::from_slice(&bytes)
            .map_err(|e| format!("config: invalid launch record: {e}"))?;
        if cfg.schema != 1
            || !(1..=8).contains(&cfg.vcpus)
            || !(128..=4096).contains(&cfg.memory_mib)
        {
            return Err("config: require schema 1, 1..8 vCPUs and 128..4096 MiB".into());
        }
        for artifact in [&mut cfg.kernel, &mut cfg.initramfs, &mut cfg.runtime] {
            artifact.path = regular_file(&artifact.path)?;
        }
        // A workload toolchain may come without a private data disk: VM mode
        // shares the project instead. A data disk still needs a toolchain.
        if cfg.data.is_some() && cfg.workload.is_none() {
            return Err("config: a private data disk needs a workload image".into());
        }
        if let Some(artifact) = &mut cfg.workload {
            artifact.path = regular_file(&artifact.path)?;
        }
        cfg.state = regular_file(&cfg.state)?;
        if let Some(data) = &mut cfg.data {
            *data = regular_file(data)?;
            if *data == cfg.state {
                return Err("config: private data disk aliases state".into());
            }
        }
        for private in std::iter::once(&cfg.state).chain(cfg.data.iter()) {
            let state_meta = fs::metadata(private).map_err(|e| e.to_string())?;
            if state_meta.len() < 8192 || state_meta.nlink() != 1 {
                return Err(
                    "config: private disk must have one link and at least 8192 bytes".into(),
                );
            }
            for artifact in cfg.artifacts() {
                let meta = fs::metadata(&artifact.path).map_err(|e| e.to_string())?;
                if (meta.dev(), meta.ino()) == (state_meta.dev(), state_meta.ino()) {
                    return Err("config: private disk aliases an immutable input".into());
                }
            }
        }
        cfg.instance_dir = fs::canonicalize(&cfg.instance_dir)
            .map_err(|e| format!("config: instance directory: {e}"))?;
        let dir = fs::metadata(&cfg.instance_dir).map_err(|e| e.to_string())?;
        if record_path.starts_with(&cfg.instance_dir) {
            return Err(
                "config: launch record must be outside the writable instance directory".into(),
            );
        }
        if !dir.is_dir() || dir.uid() != unsafe { libc::geteuid() } || dir.mode() & 0o077 != 0 {
            return Err(
                "config: instance directory must be owned by this user with mode 0700".into(),
            );
        }
        for disk in std::iter::once(&cfg.state).chain(cfg.data.iter()) {
            if disk.parent() != Some(cfg.instance_dir.as_path()) {
                return Err(
                    "config: private disks must be directly inside their instance directory".into(),
                );
            }
        }
        for artifact in cfg.artifacts() {
            if artifact.path.starts_with(&cfg.instance_dir) {
                return Err(
                    "config: immutable input must be outside the writable instance directory"
                        .into(),
                );
            }
        }
        for socket in [cfg.control_socket(), cfg.keeper_socket(), cfg.ssh_socket()] {
            let occupied = match socket.symlink_metadata() {
                Ok(_) => true,
                Err(e) if e.kind() == io::ErrorKind::NotFound => false,
                Err(e) => return Err(format!("config: socket metadata: {e}")),
            };
            if socket.as_os_str().len() > 100 || occupied {
                return Err("config: socket is occupied or its path exceeds 100 bytes".into());
            }
        }
        if let Some(proxy_raw) = cfg.proxy_socket.take() {
            let canon = fs::canonicalize(&proxy_raw)
                .map_err(|e| format!("config: proxy_socket {}: {e}", proxy_raw.display()))?;
            let meta = fs::metadata(&canon).map_err(|e| format!("config: proxy_socket: {e}"))?;
            if !meta.file_type().is_socket()
                || meta.uid() != unsafe { libc::geteuid() }
                || meta.mode() & 0o077 != 0
            {
                return Err(
                    "config: proxy_socket must be a user-owned private (0600) unix socket".into(),
                );
            }
            if canon.parent() != Some(cfg.instance_dir.as_path())
                || canon.as_os_str().len() > 100
                || canon == cfg.control_socket()
                || canon == cfg.keeper_socket()
                || canon == cfg.ssh_socket()
            {
                return Err(
                    "config: proxy_socket must be a distinct <=100-byte socket directly inside instance_dir".into(),
                );
            }
            cfg.proxy_socket = Some(canon);
        }
        if cfg.listen.ports.contains(&0) {
            return Err("config: a listen port must be 1..65535".into());
        }
        // It becomes one kernel argument and one passwd field.
        if cfg.user.as_ref().is_some_and(|u| {
            u.is_empty()
                || u.len() > 32
                || u == "root"
                || u.starts_with(|c: char| c.is_ascii_digit() || c == '-')
                || !u
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-".contains(&b))
        }) {
            return Err("config: invalid sandbox user name".into());
        }
        validate_shares(&mut cfg)?;
        validate_protections(&cfg)?;
        match cfg.store {
            Some(StoreMode::Prep) if cfg.workload.is_none() || cfg.data.is_none() => {
                return Err(
                    "config: store prep needs the preparation image and a store disk".into(),
                );
            }
            Some(StoreMode::Run) if cfg.workload.is_none() || cfg.data.is_some() => {
                return Err(
                    "config: store run needs the store as workload and no data disk".into(),
                );
            }
            _ => {}
        }
        Ok(cfg)
    }

    pub fn control_socket(&self) -> PathBuf {
        self.instance_dir.join("control.sock")
    }

    pub fn verify_artifacts(&self) -> Result<(), String> {
        self.artifacts().try_for_each(verify)
    }

    pub fn artifacts(&self) -> impl Iterator<Item = &Artifact> {
        [&self.kernel, &self.initramfs, &self.runtime]
            .into_iter()
            .chain(self.workload.iter())
    }

    pub fn keeper_socket(&self) -> PathBuf {
        self.instance_dir.join("keeper.sock")
    }

    pub fn ssh_socket(&self) -> PathBuf {
        self.instance_dir.join("ssh.sock")
    }
}

/// At most one share per role. Each is a canonical, user-owned directory that
/// contains no immutable input, private disk, socket or the instance directory,
/// and lies inside none of them, so a share cannot reach the VM's own state.
fn validate_shares(cfg: &mut Launch) -> Result<(), String> {
    if cfg.shares.len() > 3 {
        return Err("config: at most three shares (workspace, home, temp)".into());
    }
    let uid = unsafe { libc::geteuid() };
    let mut protected: Vec<PathBuf> = cfg.artifacts().map(|a| a.path.clone()).collect();
    protected.push(cfg.instance_dir.clone());
    protected.push(cfg.state.clone());
    protected.extend(cfg.data.iter().cloned());
    for i in 0..cfg.shares.len() {
        let role = cfg.shares[i].role;
        if cfg.shares[..i].iter().any(|s| s.role == role) {
            return Err(format!("config: duplicate {} share", role.as_str()));
        }
        let raw = cfg.shares[i].host_path.clone();
        if !raw.is_absolute() {
            return Err(format!(
                "config: {} share must be an absolute path",
                role.as_str()
            ));
        }
        let canon = fs::canonicalize(&raw)
            .map_err(|e| format!("config: {} share {}: {e}", role.as_str(), raw.display()))?;
        let meta = fs::metadata(&canon).map_err(|e| e.to_string())?;
        if !meta.is_dir() || meta.uid() != uid {
            return Err(format!(
                "config: {} share must be a directory owned by this user",
                role.as_str()
            ));
        }
        if canon == Path::new("/") || canon.as_os_str().len() > 512 {
            return Err(format!(
                "config: {} share path is not allowed",
                role.as_str()
            ));
        }
        for p in &protected {
            if p.starts_with(&canon) || canon.starts_with(p) {
                return Err(format!(
                    "config: {} share overlaps VM state or an immutable input",
                    role.as_str()
                ));
            }
        }
        cfg.shares[i].host_path = canon;
    }
    Ok(())
}

/// Every protected path lies inside the project share, spelled through its
/// canonical root, so the confinement rule names the path the kernel checks.
fn validate_protections(cfg: &Launch) -> Result<(), String> {
    if cfg.protect.len() > 256 {
        return Err("config: too many protected paths".into());
    }
    let root = cfg
        .shares
        .iter()
        .find(|s| s.role == ShareRole::Workspace)
        .map(|s| s.host_path.as_path());
    for p in &cfg.protect {
        let inside = root.is_some_and(|r| p.path != r && p.path.starts_with(r));
        let plain = p
            .path
            .components()
            .all(|c| !matches!(c, std::path::Component::ParentDir));
        if !inside || !plain {
            return Err(format!(
                "config: protected path {} is not inside the project share",
                p.path.display()
            ));
        }
    }
    Ok(())
}

fn regular_file(path: &Path) -> Result<PathBuf, String> {
    let path = fs::canonicalize(path).map_err(|e| format!("config: {}: {e}", path.display()))?;
    let meta = fs::metadata(&path).map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.len() == 0 {
        return Err(format!(
            "config: {} is not a nonempty regular file",
            path.display()
        ));
    }
    Ok(path)
}

fn verify(artifact: &Artifact) -> Result<(), String> {
    if artifact.sha256.len() != 64 || !artifact.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("config: invalid SHA-256".into());
    }
    let mut hasher = Sha256::new();
    let mut file = File::open(&artifact.path).map_err(|e| format!("config: input: {e}"))?;
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("config: hashing: {e}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let actual: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    if actual != artifact.sha256.to_ascii_lowercase() {
        return Err(format!(
            "config: SHA-256 mismatch: {}",
            artifact.path.display()
        ));
    }
    Ok(())
}
