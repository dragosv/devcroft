use crate::keeper;
use nono::{AccessMode, CapabilitySet, Sandbox, SignalMode};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

const SOCKET: &str = "/run/keeper/control.sock";
const SSH_SOCKET: &str = "/run/keeper/ssh.sock";
const EGRESS_PROXY_PORT: u16 = 18080;
const VSOCK_PROXY_PORT: u32 = 1027;
const MAX_TRANSPORT_RELAYS: usize = 24;

struct RelaySlot(Arc<AtomicUsize>);

impl RelaySlot {
    fn try_acquire(active: &Arc<AtomicUsize>) -> Option<Self> {
        active
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                (current < MAX_TRANSPORT_RELAYS).then_some(current + 1)
            })
            .ok()
            .map(|_| Self(Arc::clone(active)))
    }
}

impl Drop for RelaySlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn vsock_listener(port: u32) -> io::Result<OwnedFd> {
    // SAFETY: checked socket result is uniquely owned; sockaddr is initialized.
    unsafe {
        let raw = libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd = OwnedFd::from_raw_fd(raw);
        let mut addr: libc::sockaddr_vm = std::mem::zeroed();
        addr.svm_family = libc::AF_VSOCK as _;
        addr.svm_cid = libc::VMADDR_CID_ANY;
        addr.svm_port = port;
        if libc::bind(
            raw,
            (&addr as *const libc::sockaddr_vm).cast(),
            std::mem::size_of_val(&addr) as _,
        ) != 0
            || libc::listen(raw, 16) != 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(fd)
    }
}

fn relay(mut incoming: UnixStream, path: &str) -> io::Result<()> {
    // UnixStream is used only for fd I/O here, never AF_UNIX address queries.
    // Both directions retain EOF independently. No protocol parsing in the relay.
    let mut outgoing = UnixStream::connect(path)?;
    let mut reader = incoming.try_clone()?;
    let mut writer = outgoing.try_clone()?;
    let upstream = std::thread::spawn(move || {
        let result = io::copy(&mut reader, &mut writer);
        let _ = writer.shutdown(Shutdown::Write);
        result
    });
    let downstream = io::copy(&mut outgoing, &mut incoming);
    let _ = outgoing.shutdown(Shutdown::Both);
    // Write before Read, never Both at once: libkrun repeats the guest's
    // shutdown flags on its host Unix socket, and on macOS a combined shutdown
    // fails with ENOTCONN once the host client has half-closed, so the client
    // never sees EOF until the proxy reaper runs (measured, 5 s).
    let _ = incoming.shutdown(Shutdown::Write);
    // Wake a reader if the keeper closed after sending Exit without host EOF.
    let _ = incoming.shutdown(Shutdown::Read);
    let _ = upstream
        .join()
        .map_err(|_| io::Error::other("relay panicked"))?;
    downstream?;
    Ok(())
}

fn serve_transport(transport: OwnedFd, path: &'static str) -> io::Result<()> {
    let active = Arc::new(AtomicUsize::new(0));
    loop {
        // SAFETY: accept4 returns a new owned fd. Only stream byte I/O is used.
        let fd = unsafe {
            libc::accept4(
                transport.as_raw_fd(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                libc::SOCK_CLOEXEC,
            )
        };
        if fd < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        let stream = unsafe { UnixStream::from_raw_fd(fd) };
        let Some(slot) = RelaySlot::try_acquire(&active) else {
            drop(stream);
            continue;
        };
        std::thread::spawn(move || {
            let _slot = slot;
            if let Err(e) = relay(stream, path) {
                eprintln!("guest relay: {e}");
            }
        });
    }
}

fn vsock_connect_host(port: u32) -> io::Result<OwnedFd> {
    // SAFETY: checked socket/connect result; sockaddr_vm initialized cleanly.
    unsafe {
        let raw = libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd = OwnedFd::from_raw_fd(raw);
        let mut addr: libc::sockaddr_vm = std::mem::zeroed();
        addr.svm_family = libc::AF_VSOCK as _;
        addr.svm_cid = 2; // VMADDR_CID_HOST
        addr.svm_port = port;
        if libc::connect(
            raw,
            (&addr as *const libc::sockaddr_vm).cast(),
            std::mem::size_of_val(&addr) as _,
        ) != 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(fd)
    }
}

fn relay_tcp_to_vsock(mut tcp: std::net::TcpStream, vsock_port: u32) -> io::Result<()> {
    let vsock_fd = vsock_connect_host(vsock_port)?;
    // SAFETY: vsock_fd is uniquely owned and used for stream byte I/O only.
    let mut vsock = unsafe { UnixStream::from_raw_fd(vsock_fd.into_raw_fd()) };
    let mut tcp_reader = tcp.try_clone()?;
    let mut vsock_writer = vsock.try_clone()?;
    let upstream = std::thread::spawn(move || {
        let result = io::copy(&mut tcp_reader, &mut vsock_writer);
        let _ = vsock_writer.shutdown(Shutdown::Write);
        result
    });
    let downstream = io::copy(&mut vsock, &mut tcp);
    let _ = tcp.shutdown(Shutdown::Both);
    let _ = vsock.shutdown(Shutdown::Write);
    let _ = vsock.shutdown(Shutdown::Read);
    let _ = upstream
        .join()
        .map_err(|_| io::Error::other("egress relay panicked"))?;
    downstream?;
    Ok(())
}

fn serve_egress_proxy(listener: std::net::TcpListener, vsock_port: u32) {
    let active = Arc::new(AtomicUsize::new(0));
    for stream in listener.incoming() {
        let Ok(client) = stream else { return };
        let Some(slot) = RelaySlot::try_acquire(&active) else {
            drop(client);
            continue;
        };
        std::thread::spawn(move || {
            let _slot = slot;
            if let Err(e) = relay_tcp_to_vsock(client, vsock_port) {
                eprintln!("guest egress relay: {e}");
            }
        });
    }
}

/// A small HTTP identity fixture, not the later Redis/build/service workload.
fn http_fixture(listener: std::net::TcpListener, id: String) {
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { return };
        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(3)));
        let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(3)));
        let mut header = Vec::new();
        let mut byte = [0];
        while header.len() < 1024 && !header.ends_with(b"\r\n\r\n") {
            if stream.read(&mut byte).ok() != Some(1) {
                break;
            }
            header.push(byte[0]);
        }
        if !header.ends_with(b"\r\n\r\n") {
            continue;
        }
        let body = format!("instance={id}\n");
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(response.as_bytes());
    }
}

/// Mount points of the host directories init shared through virtio-fs. A
/// native sandbox can write its project, HOME and scratch directory, so the
/// keeper grants exactly these, read and write, before restricting itself.
fn shared_mounts() -> io::Result<Vec<std::path::PathBuf>> {
    let mounts = std::fs::read_to_string("/proc/mounts")?;
    Ok(mounts
        .lines()
        .filter_map(|line| {
            let mut fields = line.split(' ');
            let (_, target, kind) = (fields.next()?, fields.next()?, fields.next()?);
            (kind == "virtiofs").then(|| unescape_mount_path(target))
        })
        .collect())
}

/// The project's Nix store (`/nix`) and the preparation image (`/prep`) init
/// mounted from `dcstore=`, each with the access its mount allows: the store
/// is writable only while a preparation VM fills it.
fn store_mounts() -> io::Result<Vec<(std::path::PathBuf, AccessMode)>> {
    let mounts = std::fs::read_to_string("/proc/mounts")?;
    Ok(mounts
        .lines()
        .filter_map(|line| {
            let mut fields = line.split(' ');
            let (_, target, _, options) = (
                fields.next()?,
                fields.next()?,
                fields.next()?,
                fields.next()?,
            );
            if target != "/nix" && target != "/prep" {
                return None;
            }
            let read_only = options.split(',').any(|o| o == "ro");
            let mode = if read_only {
                AccessMode::Read
            } else {
                AccessMode::ReadWrite
            };
            Some((std::path::PathBuf::from(target), mode))
        })
        .collect())
}

/// The uid and gid of the sandbox's user, as native Linux has them.
const SANDBOX_ID: u32 = 1000;
/// What names that user, as a native view writes it (`fleet::mount::Identity`).
const IDENTITY_FILES: [&str; 3] = ["/etc/passwd", "/etc/group", "/etc/hosts"];

/// The sandbox's user, from the trusted helper's `dcuser=` kernel argument;
/// `None` in a preparation VM and in the measured fixtures, which stay root.
fn sandbox_user(cmdline: &str) -> Option<&str> {
    cmdline
        .split_ascii_whitespace()
        .find_map(|arg| arg.strip_prefix("dcuser="))
        .filter(|user| !user.is_empty())
}

/// Write the user's identity files and its variables.
fn name_sandbox_user(user: &str) -> io::Result<()> {
    let var = |name: &str, default: &str| std::env::var(name).unwrap_or_else(|_| default.into());
    let (home, shell) = (var("HOME", "/home/devcroft"), var("SHELL", "/bin/sh"));
    std::fs::create_dir_all("/etc")?;
    let id = SANDBOX_ID;
    for (path, text) in IDENTITY_FILES.into_iter().zip([
        format!("{user}:x:{id}:{id}::{home}:{shell}\nnobody:x:65534:65534::/:{shell}\n"),
        format!("{user}:x:{id}:\nnogroup:x:65534:\n"),
        "127.0.0.1 localhost\n::1 localhost\n".to_owned(),
    ]) {
        // The agents fixture mounts its own, read-only.
        if !std::path::Path::new(path).exists() {
            std::fs::write(path, text)?;
        }
    }
    // SAFETY: still single-threaded.
    unsafe {
        std::env::set_var("USER", user);
        std::env::set_var("LOGNAME", user);
    }
    Ok(())
}

/// Become the sandbox's user for good: the keeper and every session it starts.
/// The paths the keeper itself uses, and the targets of its denial checks,
/// change owner first, so what denies those checks is still Landlock.
///
/// Every capability goes with root, except `CAP_NET_BIND_SERVICE` when
/// `low_ports`: Landlock decides which port a session may bind, and this kernel
/// has no sysctl to say that a port's number doesn't.
fn become_sandbox_user(low_ports: bool) -> io::Result<()> {
    for path in [
        "/run/keeper",
        SOCKET,
        SSH_SOCKET,
        "/workspace",
        "/workspace/instance-id",
        "/home/devcroft",
        "/private",
        "/private/credential",
        "/bin/readonly-data",
    ] {
        match std::os::unix::fs::chown(path, Some(SANDBOX_ID), Some(SANDBOX_ID)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                return Err(io::Error::other(format!("chown {path}: {e}")));
            }
            _ => {}
        }
    }
    // SAFETY: plain calls, made while the process is single-threaded, so the
    // whole process changes together.
    unsafe {
        if libc::prctl(
            libc::PR_SET_KEEPCAPS,
            libc::c_ulong::from(low_ports),
            0,
            0,
            0,
        ) != 0
            || libc::setgroups(0, std::ptr::null()) != 0
            || libc::setresgid(SANDBOX_ID, SANDBOX_ID, SANDBOX_ID) != 0
            || libc::setresuid(SANDBOX_ID, SANDBOX_ID, SANDBOX_ID) != 0
        {
            return Err(io::Error::last_os_error());
        }
        if low_ports {
            keep_only_net_bind_service()?;
        }
        if libc::setuid(0) == 0 {
            return Err(io::Error::other("root could be regained"));
        }
    }
    Ok(())
}

/// Reduce this process to `CAP_NET_BIND_SERVICE`, kept across exec.
fn keep_only_net_bind_service() -> io::Result<()> {
    const CAP_NET_BIND_SERVICE: u32 = 10;
    const VERSION_3: u32 = 0x2008_0522;
    let bit = 1u32 << CAP_NET_BIND_SERVICE;
    // `cap_user_header_t`, then two `cap_user_data_t` of effective, permitted
    // and inheritable.
    let header = [VERSION_3, 0];
    let data = [bit, bit, bit, 0, 0, 0];
    // SAFETY: both arrays have the layout and length version 3 reads, and
    // outlive the call; `prctl` takes plain integers.
    unsafe {
        if libc::syscall(libc::SYS_capset, header.as_ptr(), data.as_ptr()) != 0
            || libc::prctl(
                libc::PR_CAP_AMBIENT,
                libc::PR_CAP_AMBIENT_RAISE as libc::c_ulong,
                libc::c_ulong::from(CAP_NET_BIND_SERVICE),
                0,
                0,
            ) != 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// The loopback TCP ports the project declares (`[network] ports`, `loopback`),
/// from the trusted helper's `dcports=` kernel argument.
#[derive(Debug, PartialEq)]
enum Listen {
    Nothing,
    Ports(Vec<u16>),
    Any,
}

impl Listen {
    fn parse(cmdline: &str) -> Result<Self, String> {
        let Some(value) = cmdline
            .split_ascii_whitespace()
            .find_map(|arg| arg.strip_prefix("dcports="))
        else {
            return Ok(Self::Nothing);
        };
        if value == "any" {
            return Ok(Self::Any);
        }
        value
            .split(',')
            .map(|p| p.parse::<u16>().ok().filter(|p| *p != 0))
            .collect::<Option<_>>()
            .map(Self::Ports)
            .ok_or_else(|| format!("malformed dcports={value}"))
    }

    fn allows(&self, port: u16) -> bool {
        match self {
            Self::Nothing => false,
            Self::Ports(ports) => ports.contains(&port),
            Self::Any => true,
        }
    }

    fn any_below(&self, limit: u16) -> bool {
        match self {
            Self::Nothing => false,
            Self::Ports(ports) => ports.iter().any(|p| *p < limit),
            Self::Any => true,
        }
    }

    /// Adds a port of the guest's own. With `any`, TCP is not restricted at
    /// all, and one rule would restrict it again.
    fn connect(&self, caps: CapabilitySet, port: u16) -> CapabilitySet {
        match self {
            Self::Any => caps,
            _ => caps.allow_tcp_connect(port),
        }
    }

    fn connect_and_bind(&self, caps: CapabilitySet, port: u16) -> CapabilitySet {
        match self {
            Self::Any => caps,
            _ => caps.allow_tcp_connect(port).allow_tcp_bind(port),
        }
    }
}

/// `/proc/mounts` escapes space, tab, newline and backslash as `\ooo`.
fn unescape_mount_path(field: &str) -> std::path::PathBuf {
    use std::os::unix::ffi::OsStringExt;
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 4 <= bytes.len()
            && bytes[i + 1..i + 4].iter().all(u8::is_ascii_digit)
        {
            let code =
                (bytes[i + 1] - b'0') * 64 + (bytes[i + 2] - b'0') * 8 + (bytes[i + 3] - b'0');
            out.push(code);
            i += 4;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    std::path::PathBuf::from(std::ffi::OsString::from_vec(out))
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

/// Adopt the project's environment the preparation VM captured beside its
/// store (`/nix/.devcroft-env.json`, `nix print-dev-env --json`), as a native
/// keeper adopts the provider's environment: every session, SSH included,
/// inherits it. `PATH` is the provider's, then devcroft's runtime; the shell
/// is the first `sh` on that `PATH` inside the store, else the runtime's
/// (`align-vm-runtime-with-native` 5.2-5.3). Runs single-threaded, before
/// any thread or restriction.
fn adopt_provider_environment() -> io::Result<()> {
    link_foreign_loader()?;
    name_preparation_user()?;
    let runtime_dir = std::path::Path::new("/runtime");
    let mut path = String::new();
    if let Ok(raw) = std::fs::read("/nix/.devcroft-env.json") {
        let doc: serde_json::Value = serde_json::from_slice(&raw)
            .map_err(|e| io::Error::other(format!("provider environment: {e}")))?;
        if let Some(vars) = doc.get("variables").and_then(|v| v.as_object()) {
            for (name, var) in vars {
                if var.get("type").and_then(|t| t.as_str()) != Some("exported")
                    || NATIVE_OWNED.contains(&name.as_str())
                {
                    continue;
                }
                let Some(value) = var.get("value").and_then(|v| v.as_str()) else {
                    continue;
                };
                if name == "PATH" {
                    path = value.to_owned();
                } else {
                    // SAFETY: `run` calls this first, single-threaded, before any thread starts.
                    unsafe { std::env::set_var(name, value) };
                }
            }
        }
        eprintln!("guest keeper: adopted the provider environment from /nix/.devcroft-env.json");
    }
    if runtime_dir.is_dir() {
        // Without a prepared environment, a bundle's toolchain at /usr/bin is
        // the environment (the path `align-vm-runtime-with-native` 4.4 retires).
        if path.is_empty() && std::path::Path::new("/toolchain/usr/bin").is_dir() {
            path = "/usr/bin".to_owned();
        }
        let full = if path.is_empty() {
            "/runtime".to_owned()
        } else {
            format!("{path}:/runtime")
        };
        let shell = provider_shell(&path).unwrap_or_else(|| runtime_dir.join("sh"));
        // SAFETY: `run` calls this first, single-threaded, before any thread starts.
        unsafe {
            std::env::set_var("PATH", &full);
            std::env::set_var("DEVCROFT_SHELL", &shell);
            std::env::set_var("SHELL", &shell);
        }
        eprintln!("guest keeper: shell {}", shell.display());
        if path != "/usr/bin" {
            link_absolute_names(&full, &shell)?;
        }
    } else if !path.is_empty() {
        // SAFETY: `run` calls this first, single-threaded, before any thread starts.
        unsafe { std::env::set_var("PATH", &path) };
    }
    Ok(())
}

/// The shell of the project's own environment, in native's order
/// (`src/shell.rs`): the first `sh` on the provider's `PATH` inside a store,
/// then the one its closure already depends on. Only the preparation VM has the
/// Nix database to answer the second, and it records the answer beside the
/// environment.
fn provider_shell(path: &str) -> Option<std::path::PathBuf> {
    use crate::shell_search::{is_executable_file, on_path, store_root};
    on_path(path, "sh", &["/nix/store", "/nix/artifacts"])
        .map(|(shell, _)| shell)
        .or_else(|| {
            let recorded = std::fs::read_to_string("/nix/.devcroft-shell").ok()?;
            let shell = std::path::PathBuf::from(recorded.trim_end());
            (store_root(&shell).is_some() && is_executable_file(&shell)).then_some(shell)
        })
}

/// Flox looks its user up and stops when there is no user database, which this
/// image lacks. Written in a preparation VM only.
fn name_preparation_user() -> io::Result<()> {
    use std::path::Path;
    if !Path::new("/prep").is_dir() || Path::new("/etc/passwd").exists() {
        return Ok(());
    }
    std::fs::create_dir_all("/etc")?;
    std::fs::write(
        "/etc/passwd",
        "root:x:0:0:preparation:/tmp/prep-home:/bin/sh\n",
    )
}

/// Where an ordinary Linux binary, which mise and pixi install, looks for its
/// loader, and where that loader (nix-ld) looks for glibc and libstdc++. The
/// preparation VM fills both from cache.nixos.org, so the links dangle until
/// it has, and in a VM whose provider needs neither.
fn link_foreign_loader() -> io::Result<()> {
    use std::path::Path;
    // Only beside a project's own store: a bundle toolchain brings its loader,
    // and its `/lib` is read-only.
    if !store_mounts()?
        .iter()
        .any(|(path, _)| path == Path::new("/nix"))
    {
        return Ok(());
    }
    for (at, target) in [
        ("/lib/ld-linux-aarch64.so.1", "/nix/artifacts/host/loader"),
        (
            "/run/current-system/sw/share/nix-ld/lib",
            "/nix/artifacts/host/lib",
        ),
    ] {
        let at = Path::new(at);
        if std::fs::symlink_metadata(at).is_ok() {
            continue;
        }
        if let Some(parent) = at.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::os::unix::fs::symlink(target, at)?;
    }
    Ok(())
}

/// Rule B in the guest (`add-own-userland` D4), as a native view writes it
/// (`runtime::namespace`): `/bin/<name>` and `/usr/bin/<name>` for every base
/// name are the target its bare name resolves to on the session `PATH` (the
/// shell for `sh`), or absent when it has none, so an absolute path cannot
/// run something the name would not. The image's own entries for base names
/// are replaced. A directory that is a link elsewhere (a bundle toolchain's
/// `/usr`) is left alone. Runs before restriction, on the guest's own root.
fn link_absolute_names(path: &str, shell: &std::path::Path) -> io::Result<()> {
    use std::path::{Path, PathBuf};
    let runtime_dir = Path::new("/runtime");
    let grants = [
        PathBuf::from("/nix/store"),
        PathBuf::from("/nix/artifacts"),
        runtime_dir.to_path_buf(),
    ];
    let targets: std::collections::BTreeMap<String, PathBuf> = crate::runtime_targets::compute(
        crate::runtime_names::BASE_NAMES,
        path,
        shell,
        Some(runtime_dir),
        &grants,
    )
    .into_iter()
    .collect();
    let mut linked = 0;
    for dir in ["/bin", "/usr/bin"] {
        let dir = Path::new(dir);
        if dir.ancestors().any(|a| a.is_symlink()) {
            continue;
        }
        std::fs::create_dir_all(dir)?;
        for name in crate::runtime_names::BASE_NAMES {
            let at = dir.join(name);
            match std::fs::symlink_metadata(&at) {
                Ok(meta) if meta.is_dir() => continue,
                Ok(_) => std::fs::remove_file(&at)?,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            if let Some(target) = targets.get(*name) {
                std::os::unix::fs::symlink(target, &at)?;
                linked += 1;
            }
        }
    }
    eprintln!(
        "guest keeper: rule B: {linked} absolute-path entries for {} of {} base names",
        targets.len(),
        crate::runtime_names::BASE_NAMES.len()
    );
    Ok(())
}

pub(super) fn run() -> Result<(), Box<dyn std::error::Error>> {
    adopt_provider_environment()?;
    let cmdline = std::fs::read_to_string("/proc/cmdline")?;
    let listen = Listen::parse(&cmdline)?;
    let user = sandbox_user(&cmdline);
    if let Some(user) = user {
        name_sandbox_user(user)?;
    }
    // The keeper's own test services would hold ports the project may want.
    let fixtures = listen == Listen::Nothing;
    let listener = UnixListener::bind(SOCKET)?;
    let transport = vsock_listener(1025)?;
    let seed = crate::bootstrap::read("/dev/vdb")?;
    let ssh = if let Some(seed) = seed {
        let key = russh::keys::PrivateKey::from_openssh(&seed.host_key)?;
        let authorized = russh::keys::ssh_key::PublicKey::from_openssh(&seed.authorized_key)?;
        let services = if fixtures {
            let service = std::net::TcpListener::bind("127.0.0.1:8080")?;
            let blocked = std::net::TcpListener::bind("127.0.0.1:8081")?;
            // A live denied destination prevents a closed port masquerading as policy.
            drop(std::net::TcpStream::connect("127.0.0.1:8081")?);
            Some((service, blocked))
        } else {
            None
        };
        std::fs::write("/workspace/instance-id", &seed.instance_id)?;
        Some((
            UnixListener::bind(SSH_SOCKET)?,
            vsock_listener(1026)?,
            key,
            authorized,
            services,
            seed.instance_id,
        ))
    } else {
        None
    };
    // Prove these targets exist and are usable before restriction. In
    // particular an executing binary would fail with ETXTBSY even unconfined.
    std::fs::read("/private/credential")?;
    drop(
        std::fs::OpenOptions::new()
            .write(true)
            .open("/bin/readonly-data")?,
    );
    // A port the project did not declare, proven free now and denied below.
    // `None` with `any`, which denies no port.
    let denied_port = (12345..=u16::MAX).find(|p| !listen.allows(*p));
    if let Some(port) = denied_port {
        drop(std::net::TcpListener::bind(("0.0.0.0", port))?);
    }
    let mut caps = CapabilitySet::new()
        .allow_path("/bin", AccessMode::Read)?
        .allow_path("/workspace", AccessMode::ReadWrite)?
        .allow_path("/home/devcroft", AccessMode::ReadWrite)?
        .allow_path("/tmp", AccessMode::ReadWrite)?
        .allow_path("/dev/pts", AccessMode::ReadWrite)?
        .allow_file("/dev/ptmx", AccessMode::ReadWrite)?
        .allow_file("/dev/null", AccessMode::ReadWrite)?
        // This procfs belongs to this VM alone, as a native sandbox with its
        // own PID namespace gets its own (origin `pid-namespace`). `/dev/fd`
        // resolves through it, and bash process substitution needs that.
        .allow_path("/proc", AccessMode::Read)?
        .set_signal_mode(SignalMode::AllowSameSandbox);
    // The VM has no network device, so its loopback is its own: `any` opens
    // nothing outside it, as in a native sandbox's route-less namespace.
    if listen != Listen::Any {
        caps = caps.block_network();
    }
    if let Listen::Ports(ports) = &listen {
        for port in ports {
            caps = listen.connect_and_bind(caps, *port);
        }
    }
    if !fixtures {
        eprintln!("guest keeper: loopback ports granted: {listen:?}");
    }
    if std::path::Path::new("/runtime").is_dir() {
        // devcroft's runtime: its links and the binary they name, read and
        // executed, never written, as a native sandbox's runtime directory.
        caps = caps
            .allow_path("/runtime", AccessMode::Read)?
            .allow_file("/guest-runtime", AccessMode::Read)?;
    }
    if std::path::Path::new("/usr/bin").is_dir() && !std::path::Path::new("/usr").is_symlink() {
        // Rule B's `/usr/bin` entries, read and executed like `/bin`'s.
        caps = caps.allow_path("/usr/bin", AccessMode::Read)?;
    }
    if std::path::Path::new("/prep").is_dir() && std::path::Path::new("/etc/passwd").is_file() {
        caps = caps.allow_file("/etc/passwd", AccessMode::Read)?;
    }
    if user.is_some() {
        for path in IDENTITY_FILES {
            caps = caps.allow_file(path, AccessMode::Read)?;
        }
    }
    for (store, mode) in store_mounts()? {
        caps = caps.allow_path(&store, mode)?;
        eprintln!(
            "guest keeper: store mount granted: {} ({mode:?})",
            store.display()
        );
    }
    for share in shared_mounts()? {
        caps = caps.allow_path(&share, AccessMode::ReadWrite)?;
        eprintln!(
            "guest keeper: shared directory granted: {}",
            share.display()
        );
    }
    if std::path::Path::new("/private-base/rootfs/.baseline-ready").is_file() {
        // The base and bound workspace must be disjoint Landlock subtrees.
        caps = caps.allow_path("/private-base/rootfs", AccessMode::Read)?;
    }
    if std::path::Path::new("/toolchain/usr/bin/gcc").is_file() {
        caps = listen.connect_and_bind(caps.allow_path("/toolchain", AccessMode::Read)?, 6379);
    }
    if ssh.is_some() && fixtures {
        caps = caps.allow_tcp_connect(8080);
    }
    let agent_probe = std::path::Path::new("/toolchain/usr/bin/codex").is_file()
        && std::path::Path::new("/toolchain/usr/bin/claude").is_file();
    if agent_probe {
        // Bun opens the guest entropy device directly (rather than only using
        // getrandom). Give this exact read-only device, never all of /dev.
        caps = listen.connect_and_bind(caps.allow_file("/dev/urandom", AccessMode::Read)?, 443);
    }
    if std::path::Path::new("/toolchain/editor/node_modules/code-server/out/node/entry.js")
        .is_file()
        || std::path::Path::new("/toolchain/usr/bin/code-server").is_file()
    {
        caps = listen.connect_and_bind(caps, 9090);
    }
    #[cfg(feature = "remote-ssh-fixture")]
    {
        // Trusted Remote-SSH row only: VS Code's server is pinned to this port
        // by `remote.SSH.serverPickPortsFromRange`; no other port is added.
        caps = listen.connect_and_bind(caps, 9091);
        eprintln!("guest keeper: trusted Remote-SSH fixture port 9091");
    }
    let egress_listener = match vsock_connect_host(VSOCK_PROXY_PORT) {
        Ok(probe) => {
            drop(probe);
            // Enable loopback listener before Landlock locks down TCP binds.
            Some(std::net::TcpListener::bind((
                "127.0.0.1",
                EGRESS_PROXY_PORT,
            ))?)
        }
        Err(_) => None,
    };
    if egress_listener.is_some() {
        caps = listen.connect(caps, EGRESS_PROXY_PORT);
        // Single-threaded prologue before spawning worker/session threads.
        let proxy_url = format!("http://127.0.0.1:{EGRESS_PROXY_PORT}");
        unsafe {
            std::env::set_var("HTTP_PROXY", &proxy_url);
            std::env::set_var("HTTPS_PROXY", &proxy_url);
            std::env::set_var("http_proxy", &proxy_url);
            std::env::set_var("https_proxy", &proxy_url);
            std::env::set_var("NO_PROXY", "localhost,127.0.0.1,::1");
            std::env::set_var("no_proxy", "localhost,127.0.0.1,::1");
        }
    }
    if std::path::Path::new("/usr/etc/ssl/certs/ca-bundle.crt").is_file() {
        unsafe {
            std::env::set_var("SSL_CERT_FILE", "/usr/etc/ssl/certs/ca-bundle.crt");
        }
    }
    if let Some(user) = user {
        become_sandbox_user(agent_probe || listen.any_below(1024))?;
        eprintln!("guest keeper: running as {user} (uid {SANDBOX_ID})");
    }
    Sandbox::apply_landlock(&caps)?;
    // Denials must have a working baseline: PID 1 created these fixtures.
    let mut denials = vec![
        std::fs::read("/private/credential").map(|_| ()),
        std::fs::OpenOptions::new()
            .write(true)
            .open("/bin/readonly-data")
            .map(|_| ()),
    ];
    if let Some(port) = denied_port {
        denials.push(std::net::TcpListener::bind(("0.0.0.0", port)).map(|_| ()));
    }
    for denial in denials {
        if !matches!(denial, Err(e) if e.kind() == io::ErrorKind::PermissionDenied) {
            return Err("nono negative control did not return permission denied".into());
        }
    }
    std::fs::write("/workspace/allowed", b"nono-positive")?;
    std::env::set_current_dir("/workspace")?;
    // Both listeners and keys were prepared while single-threaded. The actual
    // reused SSH server, its tokio workers and all session/SFTP code inherit nono.
    let _blocked_destination = if let Some((
        ssh_listener,
        ssh_transport,
        key,
        authorized,
        services,
        id,
    )) = ssh
    {
        if services.is_some()
            && !matches!(std::net::TcpStream::connect("127.0.0.1:8081"), Err(e) if e.kind() == io::ErrorKind::PermissionDenied)
        {
            return Err("nono did not deny the live TCP destination".into());
        }
        crate::ssh_server::spawn(
            ssh_listener,
            key,
            authorized,
            Arc::new(keeper::LocalSessionBackend),
            agent_probe.then_some(443),
        );
        let blocked = services.map(|(http, blocked)| {
            std::thread::spawn(move || http_fixture(http, id));
            blocked
        });
        std::thread::spawn(move || {
            if let Err(e) = serve_transport(ssh_transport, SSH_SOCKET) {
                eprintln!("guest SSH transport: {e}");
                std::process::exit(1);
            }
        });
        eprintln!("guest SSH: nono applied; serving port 1026");
        blocked
    } else {
        None
    };
    let service = keeper::Keeper::new(listener, Arc::new(keeper::LocalSessionBackend));
    std::thread::spawn(move || {
        if let Err(e) = service.serve() {
            eprintln!("guest keeper: {e}");
            std::process::exit(1);
        }
    });
    if let Some(egress) = egress_listener {
        std::thread::spawn(move || serve_egress_proxy(egress, VSOCK_PROXY_PORT));
        eprintln!(
            "guest egress proxy: nono applied; listening 127.0.0.1:{EGRESS_PROXY_PORT} -> vsock:{VSOCK_PROXY_PORT}"
        );
    }
    eprintln!("guest keeper: nono applied; serving port 1025");
    // Readiness is only published after restriction and the keeper accept loop.
    std::fs::write("/tmp/keeper-ready", b"ready")?;
    serve_transport(transport, SOCKET)?;
    Ok(())
}
