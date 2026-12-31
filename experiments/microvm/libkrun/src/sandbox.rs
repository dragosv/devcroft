#[cfg(not(target_os = "linux"))]
use crate::config::Launch;
#[cfg(target_os = "linux")]
pub use crate::linux::{apply, selftest};

#[cfg(not(target_os = "linux"))]
pub fn selftest(cfg: &Launch, outside: &std::path::Path) -> Result<(), String> {
    selftest_impl(cfg, outside, None)
}

#[cfg(target_os = "macos")]
pub fn controller_test(
    cfg: &Launch,
    outside: &std::path::Path,
    socket: &std::path::Path,
) -> Result<(), String> {
    selftest_impl(cfg, outside, Some(socket))
}

#[cfg(not(target_os = "linux"))]
fn selftest_impl(
    cfg: &Launch,
    outside: &std::path::Path,
    socket: Option<&std::path::Path>,
) -> Result<(), String> {
    use std::fs::{File, OpenOptions};
    use std::io::{ErrorKind, Write};
    // This sentinel is created by the controller, never a user's real secret.
    File::open(outside).map_err(|e| format!("backend: unreadable baseline sentinel: {e}"))?;
    OpenOptions::new()
        .write(true)
        .open(outside)
        .map_err(|e| format!("backend: unwritable baseline sentinel: {e}"))?;
    if let Some(socket) = socket {
        std::os::unix::net::UnixStream::connect(socket)
            .map_err(|e| format!("backend: controller socket positive control: {e}"))?;
    }
    apply(cfg)?;
    let outside_denied =
        matches!(File::open(outside), Err(e) if e.kind() == ErrorKind::PermissionDenied);
    let outside_write_denied = matches!(OpenOptions::new().write(true).open(outside),
        Err(e) if e.kind() == ErrorKind::PermissionDenied);
    let outside_unix_connect_denied = socket.map(|path| {
        matches!(std::os::unix::net::UnixStream::connect(path),
        Err(e) if e.kind() == ErrorKind::PermissionDenied)
    });
    let runtime_write_denied = matches!(OpenOptions::new().write(true).open(&cfg.runtime.path),
        Err(e) if e.kind() == ErrorKind::PermissionDenied);
    let tcp_denied = matches!(std::net::TcpListener::bind("127.0.0.1:0"),
        Err(e) if e.kind() == ErrorKind::PermissionDenied);
    let readonly_input_works = File::open(&cfg.runtime.path).is_ok();
    let path = cfg.instance_dir.join("sandbox-positive");
    let writable_state_works = File::create(&path)
        .and_then(|mut f| f.write_all(b"positive-control"))
        .is_ok();
    let unix_works = std::os::unix::net::UnixListener::bind(cfg.control_socket()).is_ok()
        && std::os::unix::net::UnixListener::bind(cfg.keeper_socket()).is_ok()
        && std::os::unix::net::UnixListener::bind(cfg.ssh_socket()).is_ok();
    let thread_works = std::thread::spawn(|| 7).join().ok() == Some(7);
    let passed = outside_denied
        && outside_write_denied
        && outside_unix_connect_denied.unwrap_or(true)
        && runtime_write_denied
        && tcp_denied
        && readonly_input_works
        && writable_state_works
        && unix_works
        && thread_works;
    println!(
        "{}",
        serde_json::json!({"outside_denied":outside_denied,
        "outside_write_denied":outside_write_denied,"outside_unix_connect_denied":outside_unix_connect_denied,
        "runtime_write_denied":runtime_write_denied,"tcp_denied":tcp_denied,
        "readonly_input_works":readonly_input_works,"writable_state_works":writable_state_works,
        "unix_works":unix_works,"thread_works":thread_works,"passed":passed})
    );
    if passed {
        Ok(())
    } else {
        Err("backend: confinement selftest failed".into())
    }
}

pub fn close_inherited_fds() -> Result<(), String> {
    // Collect before closing: otherwise the directory iterator's own descriptor
    // would be closed underneath it. The helper is single-threaded here.
    let entries = std::fs::read_dir("/dev/fd")
        .map_err(|e| format!("backend: enumerate inherited descriptors: {e}"))?;
    let fds: Vec<i32> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().to_str()?.parse().ok())
        .filter(|fd| *fd > 2)
        .collect();
    for fd in fds {
        unsafe {
            libc::close(fd);
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub fn apply(cfg: &Launch) -> Result<(), String> {
    use std::ffi::{CStr, CString};
    unsafe extern "C" {
        fn sandbox_init(
            profile: *const libc::c_char,
            flags: u64,
            error: *mut *mut libc::c_char,
        ) -> libc::c_int;
        fn sandbox_free_error(error: *mut libc::c_char);
    }
    let profile = CString::new(profile(cfg)?).map_err(|e| e.to_string())?;
    let mut error = std::ptr::null_mut();
    // Irreversible and process-wide, before libkrun creates any worker/vCPU.
    let rc = unsafe { sandbox_init(profile.as_ptr(), 0, &mut error) };
    if rc == 0 {
        return Ok(());
    }
    let detail = if error.is_null() {
        format!("return code {rc}")
    } else {
        let detail = unsafe { CStr::from_ptr(error) }
            .to_string_lossy()
            .into_owned();
        unsafe {
            sandbox_free_error(error);
        }
        detail
    };
    Err(format!(
        "backend: pre-build Seatbelt confinement failed: {detail}"
    ))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn apply(_: &Launch) -> Result<(), String> {
    Err("backend: pre-vCPU host confinement is not implemented for this OS; refusing boot".into())
}

#[cfg(target_os = "macos")]
fn quoted(path: &std::path::Path) -> Result<String, String> {
    let path = path.to_str().ok_or("backend: non-UTF-8 confinement path")?;
    if path.chars().any(char::is_control) {
        return Err("backend: control character in confinement path".into());
    }
    Ok(format!(
        "\"{}\"",
        path.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}

/// `path`, and its subtree when `is_dir`, as a case-insensitive Seatbelt regex.
#[cfg(target_os = "macos")]
fn case_insensitive_regex(path: &std::path::Path, is_dir: bool) -> Result<String, String> {
    let path = path.to_str().ok_or("backend: non-UTF-8 confinement path")?;
    if path.chars().any(char::is_control) {
        return Err("backend: control character in confinement path".into());
    }
    let mut out = String::from("^");
    for ch in path.chars() {
        if ch.is_ascii_alphabetic() {
            out.extend(['[', ch.to_ascii_lowercase(), ch.to_ascii_uppercase(), ']']);
        } else {
            if ".^$*+?()[]{}|\\\"".contains(ch) {
                out.push('\\');
            }
            out.push(ch);
        }
    }
    out.push_str(if is_dir { "(/.*)?$" } else { "$" });
    Ok(out)
}

#[cfg(target_os = "macos")]
fn profile(cfg: &Launch) -> Result<String, String> {
    // Unlike hvi's post-resource-open profile this must also allow libkrun to
    // acquire its boot resources. The only host filesystem shares are the
    // launch record's validated `shares`; there are no TCP/UDP grants,
    // process-exec/fork grants, or other access to the operator's home.
    let mut p = String::from("(version 1)\n(deny default)\n(allow sysctl-read)\n");
    for a in cfg.artifacts() {
        p.push_str(&format!(
            "(allow file-read* (literal {}))\n",
            quoted(&a.path)?
        ));
    }
    p.push_str(&format!(
        "(allow file-read* file-write* (subpath {}))\n",
        quoted(&cfg.instance_dir)?
    ));
    // Socket creation/bind is constrained to the per-instance Unix pathname.
    for socket in [cfg.control_socket(), cfg.keeper_socket(), cfg.ssh_socket()] {
        p.push_str(&format!(
            "(allow network-bind network-inbound network-outbound (local unix-socket (path {})))\n",
            quoted(&socket)?
        ));
    }
    // Shared directories are the host paths a native sandbox of the same
    // project can write: its project root, its HOME and its scratch directory.
    for share in &cfg.shares {
        p.push_str(&format!(
            "(allow file-read* file-write* (subpath {}))\n",
            quoted(&share.host_path)?
        ));
    }
    // After the shares: the last matching rule decides. These are the denials a
    // native sandbox of the project gets (src/policy/capability_set.rs), case
    // aliases included, enforced here because the guest cannot be trusted to.
    let mut locked = Vec::new();
    for protect in &cfg.protect {
        let rx = case_insensitive_regex(&protect.path, protect.path.is_dir())?;
        let ops = match protect.access {
            crate::config::ProtectedAccess::None => {
                "file-read* file-write* file-link file-clone process-exec*"
            }
            crate::config::ProtectedAccess::ReadOnly => "file-write* file-link file-clone",
        };
        p.push_str(&format!("(deny {ops} (regex #\"{rx}\"))\n"));
        // Moving `.git` or `.devcroft` aside would put a fresh, unprotected
        // directory in its place.
        if let Some(parent) = protect.path.parent()
            && parent.file_name().is_some_and(|n| {
                n.eq_ignore_ascii_case(".git") || n.eq_ignore_ascii_case(".devcroft")
            })
            && !locked.contains(&parent)
        {
            let rx = case_insensitive_regex(parent, false)?;
            p.push_str(&format!(
                "(deny file-write-unlink file-write-create (regex #\"{rx}\"))\n"
            ));
            locked.push(parent);
        }
    }
    if let Some(proxy) = &cfg.proxy_socket {
        p.push_str(&format!(
            "(allow network-outbound (local unix-socket (path {})))\n",
            quoted(proxy)?
        ));
    }
    for path in ["/dev/null", "/dev/random", "/dev/urandom"] {
        p.push_str(&format!("(allow file-read* (literal \"{path}\"))\n"));
    }
    Ok(p)
}
