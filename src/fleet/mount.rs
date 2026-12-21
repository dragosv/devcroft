//! Per-sandbox mount namespace construction (`add-mount-isolation`).
//!
//! Closes a gap `netns` cannot: Landlock's network rules cover TCP for
//! AF_INET/AF_INET6 only, so a `connect()` to a unix socket falls through
//! to ordinary filesystem permissions and is reachable from inside a
//! sandbox whose compiled policy grants none of it — measured live
//! against the nix daemon socket (`tests/unix_socket_not_mediated.rs`,
//! proposal.md). No Landlock ABI expresses AF_UNIX, so the fix is not a
//! rule: it is not having the path in the sandbox's mount view at all.
//!
//! This module is the namespace primitive alone — entering a private
//! mount namespace and making its propagation private, mirroring
//! `netns`'s own shape (`enter_network_namespace`, `probe`) and its
//! reasoning for being built and testable independently of the mount plan
//! that consumes it (task 2, "The mount plan"). Constructing the view
//! itself — which paths get bind-mounted, from the compiled policy — is
//! that later task's job, not this module's.

use std::io;
#[cfg(target_os = "linux")]
use std::io::Write;
#[cfg(target_os = "linux")]
use std::os::unix::fs::FileTypeExt;

/// Enter a fresh user + mount namespace, with an identity uid/gid mapping
/// established so filesystem operations inside it behave normally.
///
/// The user namespace comes first, for the same reason
/// [`crate::fleet::netns::enter_network_namespace`] documents: it is what
/// makes the rest unprivileged, granting a full capability set *inside
/// it* — including the `CAP_SYS_ADMIN` the mount and remount calls this
/// module's other functions make require — without any privilege on the
/// host.
///
/// **The uid/gid mapping is not optional, and `netns` never needed one.**
/// `user_namespaces(7)`: a freshly created user namespace has no mapping
/// at all, so this process's uid/gid resolve to the overflow id (65534)
/// both inside and out until one is written. Networking never looks at
/// that, which is why `enter_network_namespace` gets away with skipping
/// it — but a `tmpfs` mount does, and creating a file on one from an
/// unmapped id fails with `EOVERFLOW`, not a permission error. Measured
/// live while building this module's own isolation test: `write()`
/// against a marker file on a freshly mounted `tmpfs`, right after
/// `unshare`, failed with exactly that before this mapping was added.
///
/// Maps the real uid/gid to `0` inside the namespace — the same
/// "fake root" convention bubblewrap and `unshare --map-root-user` use
/// (design.md M2 names bubblewrap as the reference for what a working
/// mount setup needs). Cosmetic for what the process sees as its own
/// identity inside the namespace only: outside-facing DAC checks against
/// host files still resolve through the mapping back to the real uid, so
/// this changes nothing about what the sandboxed process can actually
/// read or write on the host (`up.rs`'s own comment on
/// `enter_network_namespace` makes the identical point for `CLONE_NEWUSER`
/// generally). `setgroups` must be denied before `gid_map` is written —
/// the kernel refuses an unprivileged write to `gid_map` otherwise, since
/// without that restriction a process could use supplementary groups to
/// gain privileges the mapping did not actually grant it.
///
/// **Callers that also want a network namespace must not call
/// [`crate::fleet::netns::enter_network_namespace`] afterwards.** A
/// process may create a user namespace only once via `unshare`
/// (`user_namespaces(7)`); a second `unshare(CLONE_NEWUSER)` call fails.
/// Combining flags into one `unshare()` call — `CLONE_NEWUSER |
/// CLONE_NEWNS`, optionally `| CLONE_NEWNET` — is the caller's
/// responsibility; this function's own call covers the mount-only case
/// and is what the standalone probe and tests below exercise.
#[cfg(target_os = "linux")]
pub fn enter_mount_namespace() -> io::Result<()> {
    enter_mount_namespace_with_network(false)
}

/// [`enter_mount_namespace`], optionally also entering a network
/// namespace in the same `unshare()` call.
///
/// **This is the "caller's responsibility" that function's own doc
/// mentions**, and the reason it exists as a separate function rather
/// than making every caller combine flags by hand: mount isolation is
/// unconditional (every sandbox gets one — spec: "SHALL NOT... fall back
/// to the host's namespace") while network isolation stays conditional
/// (`CompiledPolicy::wants_network_isolation`), so `up`'s own keeper
/// spawn needs exactly this — always `CLONE_NEWNS`, `CLONE_NEWNET` only
/// sometimes — and cannot get it by calling this module's and `netns`'s
/// own entry points back to back (a second `unshare(CLONE_NEWUSER)`
/// fails). Bringing loopback up, if a network namespace was requested,
/// is still the caller's job — [`crate::fleet::netns::bring_loopback_up`]
/// needs no namespace-creation flags of its own, only the `CLONE_NEWNET`
/// this function already entered.
#[cfg(target_os = "linux")]
pub fn enter_mount_namespace_with_network(also_network: bool) -> io::Result<()> {
    let uid = unsafe { libc::getuid() };
    let gid = unsafe { libc::getgid() };
    let mut flags = libc::CLONE_NEWUSER | libc::CLONE_NEWNS;
    if also_network {
        flags |= libc::CLONE_NEWNET;
    }
    if unsafe { libc::unshare(flags) } != 0 {
        return Err(io::Error::last_os_error());
    }
    write_id_map("/proc/self/setgroups", "deny")?;
    write_id_map("/proc/self/uid_map", &format!("0 {uid} 1"))?;
    write_id_map("/proc/self/gid_map", &format!("0 {gid} 1"))?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn write_id_map(path: &str, contents: &str) -> io::Result<()> {
    std::fs::File::create(path)?.write_all(contents.as_bytes())
}

/// Become the sandbox's user, once the setup that needed uid 0 is done: `id`
/// where the view names one (`crate::identity`), else the user's own ids.
/// Call it last, after every mount, `sethostname` and the loopback ioctl,
/// and before Landlock, which would refuse the map writes.
///
/// **Why the setup's identity is not kept.** [`enter_mount_namespace_with_network`]
/// and fleet's init helper map `0 → uid`, because only uid 0 keeps its
/// capabilities across `execve` in a user namespace. Every process after
/// that saw itself as root, and some programs refuse to run as root:
/// `mariadbd` exits with "Please consult the Knowledge Base to find out
/// how to run mysqld as root!" (measured, a devbox mariadb project), and
/// postgres's `initdb` refuses root too. So this enters a nested user
/// namespace mapping the sandbox's uid onto the setup's 0 (`<uid> 0 1`).
/// Files are still owned by the real user on the host.
///
/// Nothing after this needs a capability: `apply_auto` needs none, and
/// signalling and reaping a child of the same uid need none. With no `id`, a
/// process whose outer uid is already 0 (devcroft run as root) is left as it
/// is, since that is its own identity.
#[cfg(target_os = "linux")]
pub fn become_sandbox_user(id: Option<(u32, u32)>) -> io::Result<()> {
    let (uid, gid) = match id {
        Some(id) => id,
        None => (
            outer_id("/proc/self/uid_map")?,
            outer_id("/proc/self/gid_map")?,
        ),
    };
    if uid == 0 {
        return Ok(());
    }
    if unsafe { libc::unshare(libc::CLONE_NEWUSER) } != 0 {
        return Err(io::Error::last_os_error());
    }
    write_id_map("/proc/self/setgroups", "deny")?;
    write_id_map("/proc/self/uid_map", &format!("{uid} 0 1"))?;
    write_id_map("/proc/self/gid_map", &format!("{gid} 0 1"))?;
    Ok(())
}

/// The id that uid (or gid) 0 of this process's user namespace stands for
/// in its parent, from a `uid_map`/`gid_map` line `0 <outer> <count>`.
#[cfg(target_os = "linux")]
fn outer_id(map: &str) -> io::Result<u32> {
    let text = std::fs::read_to_string(map)?;
    text.lines()
        .find_map(|line| {
            let mut fields = line.split_whitespace();
            (fields.next()? == "0").then(|| fields.next()?.parse().ok())?
        })
        .ok_or_else(|| io::Error::other(format!("{map} maps nothing onto 0: {text:?}")))
}

#[cfg(not(target_os = "linux"))]
pub fn become_sandbox_user(_id: Option<(u32, u32)>) -> io::Result<()> {
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub fn enter_mount_namespace() -> io::Result<()> {
    enter_mount_namespace_with_network(false)
}

#[cfg(not(target_os = "linux"))]
pub fn enter_mount_namespace_with_network(_also_network: bool) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "mount namespaces are Linux-only; this platform has no equivalent \
         (see docs/threat-model.md)",
    ))
}

/// Make this mount namespace's propagation private, recursively, starting
/// from `/` (design.md M1: `MS_REC | MS_PRIVATE`).
///
/// **Load-bearing, and must run before any other mount in this
/// namespace.** A fresh mount namespace inherits its parent's propagation
/// settings, which on most Linux distributions are `shared` — a mount
/// made without this call first would propagate into the host's own
/// namespace (and vice versa), which is both a correctness bug (the
/// sandbox's private `/tmp`, its narrowed `/nix` view, would leak) and
/// exactly the kind of silent scope-widening this whole change exists to
/// prevent. `MS_REC` covers every mount already visible under `/`, not
/// just `/` itself, since the inherited tree can be arbitrarily deep.
#[cfg(target_os = "linux")]
pub fn make_propagation_private() -> io::Result<()> {
    let root = c"/";
    // SAFETY: `root` is a valid, NUL-terminated path; the remaining
    // arguments are null as the private-propagation remount requires no
    // source, filesystem type, or data. This call needs `CAP_SYS_ADMIN`,
    // which the user namespace `enter_mount_namespace` already entered
    // grants inside itself.
    let ret = unsafe {
        libc::mount(
            std::ptr::null(),
            root.as_ptr(),
            std::ptr::null(),
            (libc::MS_REC | libc::MS_PRIVATE) as libc::c_ulong,
            std::ptr::null(),
        )
    };
    if ret != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub fn make_propagation_private() -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "mount namespaces are Linux-only; this platform has no equivalent \
         (see docs/threat-model.md)",
    ))
}

/// Where a fleet agent sees its own workspace (design D2a), whatever its
/// clone's path on the host: the same path in every agent, so commands,
/// prompts and build artifacts do not differ by agent, and the host's
/// layout stays out of the agent's view.
pub const WORKSPACE: &str = "/workspace";

/// Who the sandbox's user is, written into its view: an `/etc/passwd` and
/// `/etc/group` naming only that user, and an `/etc/hosts` naming `localhost`
/// and the sandbox's hostname on its loopback. `/bin/sh`, `/usr/bin/env` and
/// the other base names are the namespace's (`crate::runtime::namespace`).
///
/// **Why the view needs them at all.** It holds only what is granted, and
/// none of these is: so `getpwuid` failed for every program that asks who
/// it runs as (`initdb`, `psql`, `ssh`, git's committer identity, and
/// process-compose itself, which logged `Failed get user`), and nothing
/// resolved `localhost`, so postgres could not listen and `mysql_install_db`
/// could not resolve the hostname (measured, devbox projects). **Why synthesized rather than the host's.** The
/// host's `passwd` names the real home, where tools would then look
/// instead of the sandbox's. These files expose nothing of
/// the host but the user's name and ids, which every process already has.
///
/// Each path is a read rule with origin `identity`
/// ([`crate::policy::CompiledPolicy::with_identity`]), so it is in
/// `policy --render`, and Landlock, which binds rules to inodes, can let
/// the keeper read what only the view contains. A path a grant already
/// covers is left out of [`Identity::write`] by its caller, so a manifest that
/// grants the host's `/etc/passwd` gets the host's.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Identity {
    pub user: String,
    pub uid: u32,
    pub gid: u32,
    pub home: std::path::PathBuf,
    pub shell: std::path::PathBuf,
    /// The name the sandbox sees as its hostname, for `/etc/hosts`.
    #[serde(default)]
    pub hostname: String,
    /// The paths of those above that this view writes; the rest a grant
    /// already supplies.
    pub write: Vec<std::path::PathBuf>,
}

impl Identity {
    pub const PASSWD: &'static str = "/etc/passwd";
    pub const GROUP: &'static str = "/etc/group";
    pub const HOSTS: &'static str = "/etc/hosts";

    /// `id`'s files for a view, leaving out the paths `compiled` grants: a
    /// manifest granting the host's `/etc/passwd` gets that file.
    pub fn new(
        id: &crate::identity::SandboxIdentity,
        compiled: &crate::policy::CompiledPolicy,
        shell: &std::path::Path,
        home: &std::path::Path,
        hostname: String,
    ) -> Self {
        let mut identity = Self {
            user: id.user.clone(),
            uid: id.uid,
            gid: id.gid,
            home: home.to_path_buf(),
            shell: shell.to_path_buf(),
            hostname,
            write: Vec::new(),
        };
        let granted = |p: &std::path::Path| {
            compiled
                .filesystem_read
                .iter()
                .chain(&compiled.filesystem_allow)
                .any(|g| std::path::Path::new(&g.value) == p)
        };
        identity.write = identity
            .candidates()
            .into_iter()
            .filter(|p| !granted(p))
            .collect();
        identity
    }

    /// Every path this identity can supply, before any is left out.
    pub fn candidates(&self) -> Vec<std::path::PathBuf> {
        [Self::PASSWD, Self::GROUP, Self::HOSTS]
            .map(std::path::PathBuf::from)
            .to_vec()
    }

    #[cfg(target_os = "linux")]
    fn passwd(&self) -> String {
        format!(
            "{}:x:{}:{}::{}:{}\nnobody:x:65534:65534::/:{}\n",
            self.user,
            self.uid,
            self.gid,
            self.home.display(),
            self.shell.display(),
            self.shell.display(),
        )
    }

    /// Loopback only: an `up` sandbox with a network namespace has its own,
    /// and one without shares the host's, where these are the same names.
    #[cfg(target_os = "linux")]
    fn hosts(&self) -> String {
        let names = if self.hostname.is_empty() || self.hostname == "localhost" {
            "localhost".to_owned()
        } else {
            format!("localhost {}", self.hostname)
        };
        format!("127.0.0.1 {names}\n::1 {names}\n")
    }

    #[cfg(target_os = "linux")]
    fn group(&self) -> String {
        format!("{}:x:{}:\nnogroup:x:65534:\n", self.user, self.gid)
    }
}

/// Which procfs [`construct_view`] puts at `/proc`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcMount {
    /// A bind of the host's procfs. The only choice without a PID
    /// namespace: a fresh instance would still be the caller's namespace,
    /// and see `mount_proc`'s doc for why `/proc/self` needs the live one.
    HostBind,
    /// A fresh procfs for the PID namespace the caller is PID 1 of (fleet's
    /// init helper). It lists only that namespace's processes, which is
    /// what makes a PID namespace hide anything. The kernel refuses it in a
    /// user namespace while the only procfs visible is masked (Docker's
    /// default), so the caller needs a host, or a container run with
    /// `systempaths=unconfined`.
    Fresh,
}

/// Build the sandbox's filesystem view at `new_root` — already created,
/// currently an empty directory — and `pivot_root` into it (task group
/// 2, "The mount plan").
///
/// `new_root` becomes `/` for everything that runs after this returns:
/// the keeper itself, and every session it later spawns. Contains
/// exactly `grants` (already resolved and canonicalized by
/// [`crate::policy::CapabilityPlan::resolved_grants`] — the same
/// resolver Landlock's own grants come from, so the two cannot diverge),
/// bind-mounted at the same absolute path they have on the host, plus
/// the keeper's own unconditional system requirements this function adds
/// regardless of what the manifest granted: `/proc`, bind-mounted from
/// the host's own (needed for `/proc/self/*` to resolve correctly for
/// the keeper and for every later session — see `mount_proc`'s own doc
/// for why this is a bind rather than the fresh instance design.md
/// originally called for), and a minimal `/dev`. `/tmp` is special-cased
/// to a fresh, private `tmpfs` rather than a bind of the host's shared one
/// (task 2.1) — but only when `grants` actually contains it, since an
/// ungranted `/tmp` must stay absent from the view like anything else
/// not granted (spec: "SHALL NOT contain paths the manifest did not
/// grant").
///
/// **Must run after [`enter_mount_namespace`] and
/// [`make_propagation_private`], in that order** (design.md M1): without
/// the user+mount namespace there is no unprivileged `CAP_SYS_ADMIN` for
/// any of these `mount()` calls, and without private propagation first,
/// every mount here would leak into the host's own namespace instead of
/// staying confined to this one.
///
/// **Fails closed by construction, not by a caller-added check.** Every
/// step here is a plain `?` — the first `io::Error` stops the function
/// immediately, part-built view and all, and propagates to the caller.
/// There is no fallback path inside this function that produces a
/// working-but-weaker view; design.md M4 ("does not fall back to the
/// host's namespace") is enforced by this function simply having no
/// branch that could do that, not by a flag the caller must remember to
/// check.
#[cfg(target_os = "linux")]
pub fn construct_view(
    new_root: &std::path::Path,
    grants: &[crate::policy::ResolvedGrant],
    proxy_socket: Option<&std::path::Path>,
    proc: ProcMount,
    workspace: Option<&std::path::Path>,
    identity: Option<&Identity>,
    runtime: &crate::runtime::namespace::RuntimeView,
) -> io::Result<()> {
    let tmp_path = std::path::Path::new("/tmp");
    let synthesized =
        |p: &std::path::Path| identity.is_some_and(|i| i.write.iter().any(|w| w == p));

    mount_tmpfs(new_root)?;

    // **Three phases for /tmp, in this exact order — both the ordering
    // and the split are load-bearing, found live, not cosmetic.**
    //
    // 1. Mount /tmp *before* the grants loop below, writable regardless
    //    of its eventual mode. Mounting a filesystem over a directory
    //    hides (does not unmount) whatever was already mounted
    //    underneath it — a project root created under /tmp
    //    (`mktemp`-style worktrees, ephemeral CI directories) is exactly
    //    such a case. With /tmp mounted *after* the loop instead, the
    //    private tmpfs would land directly on top of the project root's
    //    own bind mount at `<new_root>/tmp/<project>`, and every
    //    session — the keeper's own `set_current_dir(project_root)`
    //    included — would then find nothing there. Measured: `up` on a
    //    project rooted under /tmp, with /tmp also granted, failed with
    //    a bare `ENOENT`.
    // 2. Run the grants loop with /tmp still writable, so a nested
    //    grant under /tmp (the project root, again) can create its own
    //    mount point there — `mkdir`/`touch` before `mount()` needs a
    //    writable parent.
    // 3. Only *after* the loop, finalize /tmp's own mode — a
    //    non-recursive remount, so a nested grant's own, possibly more
    //    permissive mode (the project root is `ReadWrite` even when
    //    `/tmp` itself is granted `Read`) is not silently overridden.
    //    Measured live: doing this *before* step 2 instead made every
    //    nested grant under /tmp fail with `EROFS`, trying to create a
    //    mount point under an already-read-only parent.
    //
    // The mode is the *union* of every grant naming /tmp, not the first
    // one found. `policy::SANDBOX_TEMP_DIR` grants /tmp read-write on
    // every platform, so a read-only grant for /tmp from another source
    // (such as a recorded artifact or provider grant) arrives here alongside
    // it — and devcroft's grants compose as a union (only baseline
    // *denials* win), so the answer is read-write. `find` gave the same
    // answer only because `resolved_grants` lists allow before read; making
    // the rule explicit means the answer cannot flip if that ordering ever
    // does. First seen on CI (run 34823971268): `tests/tmp_grant_ordering.rs`
    // asserted read-only and got a write.
    let tmp_mode = grants
        .iter()
        .filter(|g| g.path == tmp_path)
        .map(|g| g.mode)
        .reduce(|a, b| {
            if a == nono::AccessMode::ReadWrite || b == nono::AccessMode::ReadWrite {
                nono::AccessMode::ReadWrite
            } else {
                a
            }
        });
    if tmp_mode.is_some() {
        mount_private_tmp(new_root)?;
    }

    for grant in grants {
        // The workspace bind below supplies everything under `/workspace`.
        // A grant there was resolved against a host path that is not the
        // workspace (absent, or a host that has its own `/workspace`), so
        // binding it would put the wrong directory in the view.
        if workspace.is_some() && grant.path.starts_with(WORKSPACE) {
            continue;
        }
        if grant.path == tmp_path {
            // Handled by mount_private_tmp/finalize_tmp_mode, privately —
            // never a bind of the host's own shared /tmp (task 2.1's own
            // item, distinct from "mirror what was granted").
            continue;
        }
        if grant.path == std::path::Path::new("/dev/ptmx")
            || grant.path == std::path::Path::new("/dev/pts")
        {
            // Both owned by `setup_dev`: the view gets its *own* devpts
            // instance and a `ptmx -> pts/ptmx` symlink, never a bind of
            // the host's. They stay baseline grants for Landlock's sake
            // (the keeper restricts itself after entering the view, so
            // the rules land on the private instance). Binding the host's
            // `/dev/ptmx` here as a generic file grant was measured to
            // break every view (CI run 34825300174, ENOENT at
            // `File::create` on the already-mounted device), and binding
            // the host's `/dev/pts` is what left `openpty` failing —
            // see `setup_dev` for the kernel's reason.
            continue;
        }
        if synthesized(&grant.path) {
            // Written below, from `identity`: its rule is for that file.
            continue;
        }
        if grant.path == std::path::Path::new("/proc") {
            // Owned by the `proc` mount below. A sandbox's `/proc` grant
            // (`CompiledPolicy::with_own_procfs`) is for its *fresh* procfs;
            // bound here, the host's would sit under it, one unmount away.
            continue;
        }
        bind_mount_grant(new_root, &grant.path, grant.mode)
            .map_err(|e| ctx(e, "bind-mounting grant", &grant.path))?;
    }

    if let Some(source) = workspace {
        bind_mount_at(
            new_root,
            source,
            std::path::Path::new(WORKSPACE),
            nono::AccessMode::ReadWrite,
        )
        .map_err(|e| ctx(e, "bind-mounting the workspace", source))?;
    }

    if let Some(mode) = tmp_mode {
        finalize_tmp_mode(new_root, mode).map_err(|e| ctx(e, "finalizing /tmp mode", tmp_path))?;
    }

    match proc {
        ProcMount::HostBind => mount_proc(new_root),
        ProcMount::Fresh => mount_fresh_proc(new_root),
    }
    .map_err(|e| ctx(e, "mounting /proc", new_root))?;
    setup_dev(new_root).map_err(|e| ctx(e, "setting up /dev", new_root))?;
    setup_merged_usr_compat(new_root)
        .map_err(|e| ctx(e, "recreating merged-/usr symlinks", new_root))?;
    write_namespace(new_root, &runtime.entries)?;
    // After the workspace bind, which would otherwise cover them.
    // Writable first, each as a mount of its own, which the recursive bind
    // of the directory around it then carries along. One that is not in the
    // view was not granted.
    for path in &runtime.writable {
        let target = new_root.join(path.strip_prefix("/").unwrap_or(path));
        if target.is_dir() {
            bind_mount(&target, &target, true).map_err(|e| ctx(e, "keeping writable", path))?;
        }
    }
    for path in &runtime.read_only {
        pin_read_only(new_root, path)?;
    }
    for path in &runtime.readonly_paths {
        let target = new_root.join(path.strip_prefix("/").unwrap_or(path));
        if std::fs::symlink_metadata(&target).is_ok() {
            pin_read_only(new_root, path)?;
        }
    }
    if !runtime.masked_files.is_empty() {
        let mask_src = new_root.join(".devcroft-mask");
        if !mask_src.exists() {
            use std::os::unix::fs::PermissionsExt;
            std::fs::File::create(&mask_src)
                .map_err(|e| ctx(e, "creating mask file", &mask_src))?;
            std::fs::set_permissions(&mask_src, std::fs::Permissions::from_mode(0o000))
                .map_err(|e| ctx(e, "chmod mask file", &mask_src))?;
        }
        for path in &runtime.masked_files {
            let target = new_root.join(path.strip_prefix("/").unwrap_or(path));
            if std::fs::symlink_metadata(&target).is_ok() {
                bind_mount(&mask_src, &target, false)
                    .and_then(|()| remount_readonly(&target, false))
                    .map_err(|e| ctx(e, "masking file", path))?;
            }
        }
    }
    if let Some(identity) = identity {
        write_identity(new_root, identity)
            .map_err(|e| ctx(e, "writing the sandbox user's identity", new_root))?;
    }

    // M3: the sandbox's own proxy socket, granted here explicitly and
    // never through the generic `grants` loop above — the surrounding
    // state directory is baseline-denied, so it never appears in
    // `resolved_grants`, and that is exactly the case M3 exists to
    // correct: the state dir staying masked is right, the socket inside
    // it staying reachable is a separate, deliberate exception.
    if let Some(sock) = proxy_socket {
        bind_mount_grant(new_root, sock, nono::AccessMode::ReadWrite)?;
    }

    pivot_into(new_root)
}

#[cfg(target_os = "linux")]
fn path_to_cstring(path: &std::path::Path) -> io::Result<std::ffi::CString> {
    std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str()))
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))
}

#[cfg(target_os = "linux")]
fn mount_tmpfs(target: &std::path::Path) -> io::Result<()> {
    let target_c = path_to_cstring(target)?;
    let tmpfs = c"tmpfs";
    // SAFETY: both C strings are valid and NUL-terminated; a `tmpfs`
    // mount needs no extra data. `CAP_SYS_ADMIN` comes from the user
    // namespace already entered.
    let ret = unsafe {
        libc::mount(
            tmpfs.as_ptr(),
            target_c.as_ptr(),
            tmpfs.as_ptr(),
            0,
            std::ptr::null(),
        )
    };
    if ret != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// A fresh devpts instance at `target`, for [`setup_dev`]. `devpts` is a
/// `FS_USERNS_MOUNT` filesystem, so an unprivileged user namespace may
/// mount its own (kernel ≥ 4.7, where every devpts mount is already a
/// separate instance — `newinstance` is accepted and no longer means
/// anything). `ptmxmode=0666` is the whole point: the instance's `ptmx`
/// must be openable by the namespace's root, which owns it. `mode=0620`
/// is the conventional slave mode; no `gid=` because the host's `tty`
/// group is not mapped here and the kernel would refuse it.
#[cfg(target_os = "linux")]
fn mount_private_devpts(target: &std::path::Path) -> io::Result<()> {
    let target_c = path_to_cstring(target)?;
    let devpts = c"devpts";
    let opts = c"newinstance,ptmxmode=0666,mode=0620";
    // SAFETY: every C string is valid and NUL-terminated; `CAP_SYS_ADMIN`
    // comes from the user namespace already entered.
    let ret = unsafe {
        libc::mount(
            devpts.as_ptr(),
            target_c.as_ptr(),
            devpts.as_ptr(),
            libc::MS_NOSUID | libc::MS_NOEXEC,
            opts.as_ptr() as *const libc::c_void,
        )
    };
    if ret != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// An `io::Error` that says which step of the view failed and on what
/// path. A bare "No such file or directory" out of a dozen `mount(2)`
/// and `open(2)` calls is undiagnosable from a CI log — which is where
/// the first one was read.
#[cfg(target_os = "linux")]
fn ctx(e: io::Error, step: &str, path: &std::path::Path) -> io::Error {
    io::Error::new(e.kind(), format!("{step} {}: {e}", path.display()))
}

/// Bind-mount `source` (real, canonical, already confirmed to exist by
/// `resolved_grants`) into `new_root` at the identical absolute path it
/// has on the host, then remount it read-only if `mode` says so.
///
/// **Two `mount()` calls for a read-only bind, not one.** The kernel
/// ignores `MS_RDONLY` on the initial `MS_BIND` mount — a documented
/// Linux quirk, not an oversight here — so making a bind read-only is a
/// bind followed by an `MS_REMOUNT`. `MS_REC` on both calls covers a
/// source directory that might itself contain nested mounts (`/nix/store`
/// measured to have none today, but nothing here should assume that
/// stays true).
#[cfg(target_os = "linux")]
fn bind_mount_grant(
    new_root: &std::path::Path,
    source: &std::path::Path,
    mode: nono::AccessMode,
) -> io::Result<()> {
    bind_mount_at(new_root, source, source, mode)
}

/// [`bind_mount_grant`], with the view's path `at` chosen rather than
/// copied from the host's: how a fleet agent's workspace lands at
/// [`WORKSPACE`].
#[cfg(target_os = "linux")]
fn bind_mount_at(
    new_root: &std::path::Path,
    source: &std::path::Path,
    at: &std::path::Path,
    mode: nono::AccessMode,
) -> io::Result<()> {
    let relative = at.strip_prefix("/").unwrap_or(at);
    let target = new_root.join(relative);
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let source_type = std::fs::metadata(source)?.file_type();
    if source_type.is_dir() {
        // Idempotent: a grant nested inside an already-processed one (a
        // manifest can declare both a directory and something under it)
        // may have already created this exact directory.
        std::fs::create_dir_all(&target)?;
    } else {
        // A plain `touch` — the bind mount below is what gives it content;
        // an existing file left by a previous grant is left alone.
        if !target.exists() {
            std::fs::File::create(&target)?;
        }
    }
    bind_mount(source, &target, true)?;
    // Not applied to a character/block device: the kernel refuses an
    // unprivileged `MS_REMOUNT|MS_RDONLY` on a bind-mounted device node
    // with `EPERM` — measured live against `/dev/urandom` (`policy/
    // mod.rs`'s own `KEEPER_SYSTEM_READ` baseline grant), where the
    // identical remount succeeded moments earlier for `/usr/lib` and
    // `/etc/ld.so.cache`, so this is device-node-specific, not a general
    // remount failure. Not a gap this leaves open: mount-level read-only
    // is defense in depth here, not the enforcement point — Landlock
    // still governs actual read-vs-write access once the keeper
    // self-restricts after `pivot_root` (proposal.md: "Landlock still
    // governs access to what is visible; this governs what is visible at
    // all"), and a device special file's mount-level "writability" does
    // not correspond to mutable persistent state the way a regular
    // file's does anyway.
    if mode == nono::AccessMode::Read
        && !source_type.is_char_device()
        && !source_type.is_block_device()
    {
        remount_readonly(&target, true)?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn bind_mount(
    source: &std::path::Path,
    target: &std::path::Path,
    recursive: bool,
) -> io::Result<()> {
    let source_c = path_to_cstring(source)?;
    let target_c = path_to_cstring(target)?;
    let flags = libc::MS_BIND | if recursive { libc::MS_REC } else { 0 };
    // SAFETY: both C strings are valid, NUL-terminated, and outlive this
    // call; a plain bind mount needs no filesystem type or extra data.
    let ret = unsafe {
        libc::mount(
            source_c.as_ptr(),
            target_c.as_ptr(),
            std::ptr::null(),
            flags as libc::c_ulong,
            std::ptr::null(),
        )
    };
    if ret != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// `recursive`: `true` for an ordinary granted subtree, where everything
/// underneath belongs to the same grant and should uniformly become
/// read-only — the common case, and what every caller except `/tmp`'s
/// own finalization uses.
///
/// `false` for `/tmp` specifically, and the reasoning is narrower than
/// it might look. **Measured with a minimal, `nono`-free reproduction
/// (a plain `unshare` + two `mount()` calls) before relying on either
/// answer**: recursively remounting a parent tmpfs read-only
/// (`MS_REMOUNT|MS_BIND|MS_RDONLY|MS_REC`) did *not* observably affect
/// an independently bind-mounted directory already nested underneath —
/// writes into the nested mount kept succeeding, only the parent's own
/// top-level entries became read-only. So `MS_REC` on a `remount` is not
/// proven dangerous here the way an initial guess assumed. Kept
/// non-recursive anyway because it is still the narrower, more
/// literally-correct request — "make this one mount read-only", not
/// "and whatever the kernel's `MS_REC` remount semantics happen to reach
/// today" — and the safer choice does not depend on an undocumented
/// behavior continuing to hold across kernel versions.
#[cfg(target_os = "linux")]
fn remount_readonly(target: &std::path::Path, recursive: bool) -> io::Result<()> {
    let target_c = path_to_cstring(target)?;
    let mut flags = libc::MS_BIND | libc::MS_REMOUNT | libc::MS_RDONLY | locked_flags(&target_c)?;
    if recursive {
        flags |= libc::MS_REC;
    }
    // SAFETY: `target_c` is valid and NUL-terminated; a remount needs no
    // source, filesystem type, or extra data.
    let ret = unsafe {
        libc::mount(
            std::ptr::null(),
            target_c.as_ptr(),
            std::ptr::null(),
            flags as libc::c_ulong,
            std::ptr::null(),
        )
    };
    if ret != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The flags a remount of `target` must keep, read from the mount as it is.
///
/// **Without these, a read-only grant on any `nosuid`, `nodev` or `noexec`
/// mount fails the whole view with `EPERM`.** A mount inherited into a
/// user namespace has those flags (and its atime mode) *locked*: a remount
/// may add restrictions but may not drop one, and a remount that does not
/// name a flag drops it. Found through fleet (a manifest reading `/proc`,
/// which is `nosuid,nodev,noexec`), then measured to be general: through
/// `__mount_view_probe`, a read-only grant of `/dev/shm` failed the same
/// way while one of `/usr/share` worked. That made every `up` whose
/// manifest reads such a path fail. The same fix bubblewrap applies.
#[cfg(target_os = "linux")]
fn locked_flags(target: &std::ffi::CStr) -> io::Result<libc::c_ulong> {
    // SAFETY: `statvfs` is plain-old-data, fully written by the call.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: a valid NUL-terminated path and a valid out-pointer.
    if unsafe { libc::statvfs(target.as_ptr(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let pairs = [
        (libc::ST_NOSUID, libc::MS_NOSUID),
        (libc::ST_NODEV, libc::MS_NODEV),
        (libc::ST_NOEXEC, libc::MS_NOEXEC),
        (libc::ST_NOATIME, libc::MS_NOATIME),
        (libc::ST_NODIRATIME, libc::MS_NODIRATIME),
        (libc::ST_RELATIME, libc::MS_RELATIME),
    ];
    Ok(pairs
        .iter()
        .filter(|(st_flag, _)| st.f_flag & st_flag != 0)
        .fold(0, |acc, (_, ms_flag)| acc | ms_flag))
}

/// A fresh, private `tmpfs` at `<new_root>/tmp` — never a bind of the
/// host's own shared `/tmp` (task 2.1). Conventional `1777` permissions
/// (world-writable, sticky), matching every real `/tmp` a tool invoked
/// inside a session would expect.
///
/// **Deliberately left writable here — read-only mode, if any, is
/// finalized separately, later, by [`finalize_tmp_mode`].** A project
/// root physically nested under `/tmp` on the host (`mktemp`-style
/// worktrees, ephemeral CI directories) needs to create its *own* bind
/// mount somewhere under this tmpfs later in [`construct_view`]'s grants
/// loop, and creating a mount point — `mkdir`/`touch` on a plain path,
/// before the `mount()` call itself — needs a writable parent. Making
/// `/tmp` read-only here, before that loop runs, would fail every such
/// nested grant with `EROFS`. Measured live while fixing the ordering
/// bug this function's sibling doc already describes.
#[cfg(target_os = "linux")]
fn mount_private_tmp(new_root: &std::path::Path) -> io::Result<()> {
    let target = new_root.join("tmp");
    std::fs::create_dir_all(&target)?;
    mount_tmpfs(&target)?;
    std::fs::set_permissions(
        &target,
        std::os::unix::fs::PermissionsExt::from_mode(0o1777),
    )?;
    Ok(())
}

/// The second half of `/tmp`'s handling, run *after* the grants loop —
/// remounts `/tmp` itself read-only if it only had a read-only grant (no
/// read-write grant), so "the view mirrors what was granted" holds for `/tmp`
/// too, not just for everything routed through the generic bind-mount path.
/// Found live: an earlier version always left `/tmp` writable regardless of the
/// grant's own mode, so `policy --render` could show `Read` while the
/// constructed view stayed writable until Landlock's own restriction caught up.
///
/// **Non-recursive, deliberately** — see [`remount_readonly`]'s own doc
/// for the measurement behind that choice: a project root nested under
/// `/tmp` with its own, more permissive grant already has its own
/// separate mount by the time this runs, and the narrower request is
/// what's actually wanted regardless of how a recursive one happens to
/// behave.
#[cfg(target_os = "linux")]
fn finalize_tmp_mode(new_root: &std::path::Path, mode: nono::AccessMode) -> io::Result<()> {
    if mode == nono::AccessMode::Read {
        remount_readonly(&new_root.join("tmp"), false)?;
    }
    Ok(())
}

/// A recursive bind mount of the host's own `/proc` at `<new_root>/proc`
/// — corrected live from a first attempt at a *fresh* `procfs` instance,
/// which is what design.md originally described and turned out to be
/// wrong in a load-bearing way, not just a style choice.
///
/// **A fresh `mount("proc", ...)` needs `CAP_SYS_ADMIN` in the user
/// namespace that owns the *PID* namespace being displayed — measured
/// live: `EPERM`, on the very first real test of this code, after every
/// preceding bind mount in the same view (including other read-only
/// remounts) succeeded.** Task 0.4 deliberately did not take a private
/// PID namespace, so the PID namespace here is still the host's, owned
/// by the *initial* user namespace — not the one this process's own
/// `enter_mount_namespace` created, which is the only one this process
/// has real privilege in. A bind mount sidesteps this entirely: it does
/// not create a new procfs superblock, only exposes an existing,
/// already-mounted one at a new path, which needs nothing beyond the
/// `CAP_SYS_ADMIN` already held for every other bind mount in this view.
///
/// **This still gets `/proc/self` right for every later session, not
/// just the keeper — the property a snapshot bind of individual
/// `/proc/self/*` entries could not have provided.** `/proc/self` is a
/// magic symlink resolved fresh per reading process at lookup time,
/// resolved through whichever procfs *superblock* backs the path — bind
/// or original makes no difference, since neither creates a new
/// superblock; the bind mount here still exposes the host's one, real,
/// live procfs instance, scoped to the one pid namespace every process
/// in this view — the keeper and everything it later spawns — actually
/// runs in. A bind of individual leaves (`/proc/self/exe`, ...) would
/// have frozen to whichever pid happened to perform the bind.
///
/// **The cost is larger than design.md's first pass claimed, and that
/// claim is corrected rather than left standing.** It described the view
/// as exposing only the handful of `/proc/self/*` entries design.md
/// Open Question 1 measured as needed. That was never achievable without
/// owning the PID namespace (this measurement is what proves it), so the
/// honest statement is the one open question 2 already made about
/// process visibility in general: without a private PID namespace, a
/// full directory listing under this mount enumerates every host
/// process, exactly as it would with no mount view at all. Narrower
/// `/proc` visibility remains available only by taking PID isolation —
/// unchanged from open question 2's own conclusion, now stated for the
/// right reason.
#[cfg(target_os = "linux")]
fn mount_proc(new_root: &std::path::Path) -> io::Result<()> {
    let target = new_root.join("proc");
    std::fs::create_dir_all(&target)?;
    bind_mount(std::path::Path::new("/proc"), &target, true)
}

/// A fresh procfs at `<new_root>/proc`, for [`ProcMount::Fresh`]. Mounted
/// after the grants loop, like the bind, so it covers any `/proc/...`
/// grant bound there from the host's instance.
#[cfg(target_os = "linux")]
fn mount_fresh_proc(new_root: &std::path::Path) -> io::Result<()> {
    let target = new_root.join("proc");
    std::fs::create_dir_all(&target)?;
    let target_c = path_to_cstring(&target)?;
    // SAFETY: valid NUL-terminated strings and a null data pointer.
    let ret = unsafe {
        libc::mount(
            c"proc".as_ptr(),
            target_c.as_ptr(),
            c"proc".as_ptr(),
            libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
            std::ptr::null(),
        )
    };
    if ret != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// **`/dev/pts` and `/dev/ptmx` are built here, as a private devpts
/// instance plus a `ptmx -> pts/ptmx` symlink — the container shape —
/// never as binds of the host's.** They are still baseline grants
/// (`policy/mod.rs`'s `KEEPER_SYSTEM_READWRITE`) so Landlock allows
/// them; the keeper restricts itself after entering the view, so those
/// rules attach to the instance mounted here.
///
/// **Why not bind the host's, which is what this did first.** Measured
/// on a GitHub `ubuntu-latest` runner — a systemd host with a devtmpfs
/// `/dev`, where `/dev/ptmx` is a device node rather than Docker's
/// symlink into `/dev/pts` — every pty session failed with
/// `openpty /dev/ptmx: No such file or directory` (CI run 34828395635,
/// once the keeper's spawn errors named their step). The kernel's
/// reason, from `fs/devpts/inode.c` and `fs/namei.c`: opening a ptmx
/// node that is not itself inside a devpts filesystem makes
/// `devpts_acquire` look for a `pts` *sibling* of that node
/// (`devpts_ptmx_path` → `path_pts`), and `path_pts` first requires the
/// node's parent directory to be reachable within the node's own mount
/// (`path_connected`). A bind mount of a single file has no parent
/// inside it, so the lookup fails with `ENOENT` before it ever sees the
/// `pts` next door — the kernel's own comment names "bind-mounting
/// `/dev/pts/ptmx` to `/ptmx`" as the unsupported case, and a single-file
/// bind to `/dev/ptmx` is that case from the kernel's side. The symlink
/// shape avoids it (`open` lands on a path *inside* the devpts), but the
/// host's `/dev/pts/ptmx` carries `ptmxmode=000` on Debian/Ubuntu, and
/// this view's user namespace maps only the keeper's own uid to root —
/// host root is unmapped, so `CAP_DAC_OVERRIDE` does not reach that
/// inode and a symlink to the *host's* instance would fail with
/// `EACCES` instead. A private instance, mounted in this namespace with
/// `ptmxmode=0666`, is owned by the namespace's root and has neither
/// problem. It is also what Docker does, which is why the devcontainer
/// never showed any of this.
///
/// Consequence worth stating: ptys allocated inside a sandbox live in
/// its own instance and are not visible in the host's `/dev/pts`. Nothing
/// in devcroft reads them from outside — the keeper allocates and owns
/// every session's pty from inside the view.
#[cfg(target_os = "linux")]
fn setup_dev(new_root: &std::path::Path) -> io::Result<()> {
    let dev = new_root.join("dev");
    std::fs::create_dir_all(&dev)?;

    for name in ["null", "urandom", "tty"] {
        let source = std::path::Path::new("/dev").join(name);
        if !source.exists() {
            continue;
        }
        let target = dev.join(name);
        // Idempotent against the grants loop, which binds `/dev/null` and
        // `/dev/urandom` itself: `File::create` on an already-mounted
        // device is an `open(2)` of that device, not a touch.
        if std::fs::symlink_metadata(&target).is_err() {
            std::fs::File::create(&target)?;
        }
        bind_mount(&source, &target, false)?;
    }

    let pts = dev.join("pts");
    std::fs::create_dir_all(&pts)?;
    mount_private_devpts(&pts).map_err(|e| ctx(e, "mounting private devpts at", &pts))?;
    std::os::unix::fs::symlink("pts/ptmx", dev.join("ptmx"))?;

    // Dynamic, not bound, for the identical reason `/proc` itself is a
    // live mount rather than a snapshot: correct only if resolved fresh
    // per reading process, which a symlink into the live `/proc` mount
    // above gives for free.
    std::os::unix::fs::symlink("/proc/self/fd", dev.join("fd"))?;
    for (name, fd) in [("stdin", 0), ("stdout", 1), ("stderr", 2)] {
        std::os::unix::fs::symlink(format!("/proc/self/fd/{fd}"), dev.join(name))?;
    }

    Ok(())
}

/// Recreate the traditional top-level `/lib`, `/lib64`, `/bin`, `/sbin`
/// symlinks inside `new_root`, on a host that has them — found live, not
/// anticipated from design.md M2's own mention of "merged-`/usr`
/// symlinks" as something bubblewrap's mount setup has to get right.
///
/// **Why this is needed even though the *targets* are already bind-mounted.**
/// `resolved_grants` canonicalizes every entry — a granted `/lib` becomes
/// its real target, `/usr/lib`, and only `/usr/lib` gets a directory and
/// a bind mount in this view. That is correct for anything that opens a
/// path *through* Landlock's own resolution, which also follows symlinks
/// to their target. It is not correct for an ELF binary's own hard-coded
/// interpreter path: a binary linked on this exact host names its
/// dynamic linker `/lib/ld-linux-aarch64.so.1` — literally, not
/// `/usr/lib/ld-linux-aarch64.so.1` — and the kernel's loader resolves
/// that path *inside the view*, where `/lib` does not exist at all
/// unless something creates it. Measured: `connect_probe` (this
/// module's own live isolation check) failed with a plain `ENOENT` on
/// exec, not a linker error, until this function existed.
///
/// Checks each name individually and only recreates it if the *host*
/// itself has it as a symlink — some hosts (or some of these four names,
/// per host) may not, and inventing one this host doesn't have would be
/// exactly the "guessing" this project measures against rather than
/// assumes.
#[cfg(target_os = "linux")]
fn setup_merged_usr_compat(new_root: &std::path::Path) -> io::Result<()> {
    for name in ["lib", "lib64", "bin", "sbin"] {
        let host_path = std::path::Path::new("/").join(name);
        let Ok(target) = std::fs::read_link(&host_path) else {
            continue;
        };
        let view_path = new_root.join(name);
        // `symlink_metadata`, not `exists()`: this must detect anything
        // already at this exact path — including a broken symlink, which
        // `exists()` (follows symlinks) would misreport as absent.
        if std::fs::symlink_metadata(&view_path).is_ok() {
            continue;
        }
        std::os::unix::fs::symlink(&target, &view_path)?;
    }
    Ok(())
}

/// The namespace's links, before the pivot and after the merged-`/usr`
/// symlinks, so each lands where its directory points. A file of the same
/// name was granted by itself and stays.
#[cfg(target_os = "linux")]
fn write_namespace(
    new_root: &std::path::Path,
    entries: &[(std::path::PathBuf, std::path::PathBuf)],
) -> io::Result<()> {
    for (at, target) in entries {
        let link = in_view(new_root, at)?;
        if std::fs::symlink_metadata(&link).is_ok() {
            continue;
        }
        if let Some(parent) = link.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::os::unix::fs::symlink(target, &link).map_err(|e| ctx(e, "linking", at))?;
    }
    Ok(())
}

/// Make `path`, already in the view through some grant, read-only there,
/// and leave the mounts inside it as they are.
#[cfg(target_os = "linux")]
fn pin_read_only(new_root: &std::path::Path, path: &std::path::Path) -> io::Result<()> {
    let target = new_root.join(path.strip_prefix("/").unwrap_or(path));
    bind_mount(&target, &target, true)
        .and_then(|()| remount_readonly(&target, false))
        .map_err(|e| ctx(e, "making read-only", path))
}

/// [`Identity`]'s files in the view, before the pivot.
#[cfg(target_os = "linux")]
fn write_identity(new_root: &std::path::Path, identity: &Identity) -> io::Result<()> {
    for path in &identity.write {
        let target = in_view(new_root, path)?;
        if std::fs::symlink_metadata(&target).is_ok() {
            continue;
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        match path.to_str() {
            Some(Identity::PASSWD) => std::fs::write(&target, identity.passwd())?,
            Some(Identity::GROUP) => std::fs::write(&target, identity.group())?,
            Some(Identity::HOSTS) => std::fs::write(&target, identity.hosts())?,
            // A record from before the namespace also listed these.
            Some("/bin/sh" | "/usr/bin/env") => continue,
            _ => {
                return Err(io::Error::other(format!(
                    "{} is not an identity path",
                    path.display()
                )));
            }
        }
    }
    Ok(())
}

/// `path`, as it lands under `new_root`: a symlinked first component
/// (`/bin -> usr/bin`) is followed within the view, never on the host.
#[cfg(target_os = "linux")]
fn in_view(new_root: &std::path::Path, path: &std::path::Path) -> io::Result<std::path::PathBuf> {
    let relative = path.strip_prefix("/").map_err(io::Error::other)?;
    let mut components = relative.components();
    let Some(first) = components.next() else {
        return Ok(new_root.to_path_buf());
    };
    let head = new_root.join(first);
    let head = match std::fs::read_link(&head) {
        Ok(target) => new_root.join(target.strip_prefix("/").unwrap_or(&target)),
        Err(_) => head,
    };
    Ok(head.join(components.as_path()))
}

/// `pivot_root` into `new_root`, then detach the old root.
///
/// `libc` has no safe wrapper for `pivot_root(2)` (unlike `mount`/
/// `umount2`), so this goes through the raw syscall — same pattern this
/// project already uses where the crate's coverage stops (`fleet::netns`'s
/// raw `ioctl` for `SIOCSIFFLAGS`).
///
/// Already-open file descriptors — the inherited control/SSH listener
/// sockets, in particular — stay valid across this regardless of what
/// happens to the old root's mount, since an open fd does not depend on
/// its path remaining resolvable.
#[cfg(target_os = "linux")]
fn pivot_into(new_root: &std::path::Path) -> io::Result<()> {
    const OLD_ROOT_NAME: &str = ".devcroft-old-root";
    let old_root = new_root.join(OLD_ROOT_NAME);
    std::fs::create_dir_all(&old_root)?;

    let new_root_c = path_to_cstring(new_root)?;
    let old_root_c = path_to_cstring(&old_root)?;
    // SAFETY: both C strings are valid, NUL-terminated paths; `pivot_root`
    // requires `new_root` to be a mount point (it is — `mount_tmpfs`
    // above made it one) and `old_root` to be beneath it (it is, by
    // construction).
    let ret = unsafe {
        libc::syscall(
            libc::SYS_pivot_root,
            new_root_c.as_ptr(),
            old_root_c.as_ptr(),
        )
    };
    if ret < 0 {
        return Err(io::Error::last_os_error());
    }

    std::env::set_current_dir("/")?;

    let old_root_from_new = std::path::Path::new("/").join(OLD_ROOT_NAME);
    let old_root_from_new_c = path_to_cstring(&old_root_from_new)?;
    // SAFETY: valid, NUL-terminated path; `MNT_DETACH` makes this succeed
    // even though the mount is still busy (this process's own cwd was
    // just there).
    let ret = unsafe { libc::umount2(old_root_from_new_c.as_ptr(), libc::MNT_DETACH) };
    if ret != 0 {
        return Err(io::Error::last_os_error());
    }
    let _ = std::fs::remove_dir(&old_root_from_new);

    Ok(())
}

/// Whether this host can give a sandbox its own mount namespace at all.
///
/// Probed by running the real thing in a throwaway child, never by
/// inspecting a sysctl or kernel version — the same reasoning
/// [`crate::fleet::netns::probe`] already applies for network namespaces,
/// since both rest on the identical unprivileged user namespace and can
/// each be independently denied by seccomp, AppArmor, or
/// `max_user_namespaces`. `doctor` reports both from this one probe
/// family rather than as separate capabilities (design.md M4, spec:
/// "Diagnosis before the attempt").
///
/// The caller supplies the path to this binary, which is re-exec'd as
/// `__mount_probe`; that subcommand performs the irreversible namespace
/// entry in a process nobody minds losing.
pub fn probe(exe: &std::path::Path) -> io::Result<bool> {
    let out = std::process::Command::new(exe)
        .arg("__mount_probe")
        .output()?;
    Ok(out.status.success())
}

/// Whether this host can give a sandbox a PID namespace with a fresh procfs
/// (`add-up-pid-namespace` D3): the real thing in a throwaway re-exec
/// (`__pidns_probe`, [`fresh_proc_in_a_new_pid_namespace`]), as [`probe`]
/// does for the mount namespace. Docker's default masks `/proc`, and the
/// kernel then refuses a fresh procfs in a user namespace; that is the case
/// this exists to catch before a plan grants `/proc`.
pub fn probe_pid_namespace(exe: &std::path::Path) -> io::Result<bool> {
    let out = std::process::Command::new(exe)
        .arg("__pidns_probe")
        .output()?;
    Ok(out.status.success())
}

/// `__pidns_probe`'s body: a user and mount namespace, then a PID namespace
/// whose first child mounts a fresh procfs. Irreversible for the caller,
/// which is why it runs in a process nobody minds losing.
#[cfg(target_os = "linux")]
pub fn fresh_proc_in_a_new_pid_namespace() -> io::Result<()> {
    enter_mount_namespace()?;
    make_propagation_private()?;
    // SAFETY: no arguments beyond the flag; affects this process only.
    if unsafe { libc::unshare(libc::CLONE_NEWPID) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: this re-exec'd probe is single-threaded; the child only makes
    // syscalls and exits.
    match unsafe { libc::fork() } {
        -1 => Err(io::Error::last_os_error()),
        0 => {
            // SAFETY: static NUL-terminated strings and a null data pointer.
            let r = unsafe {
                libc::mount(
                    c"proc".as_ptr(),
                    c"/proc".as_ptr(),
                    c"proc".as_ptr(),
                    libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
                    std::ptr::null(),
                )
            };
            // SAFETY: exiting the forked child without running destructors.
            unsafe { libc::_exit(if r == 0 { 0 } else { 1 }) }
        }
        child => {
            let mut status = 0;
            // SAFETY: our own child; `status` is a valid out-pointer.
            if unsafe { libc::waitpid(child, &mut status, 0) } < 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0 {
                Ok(())
            } else {
                Err(io::Error::other("a fresh procfs could not be mounted"))
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub fn fresh_proc_in_a_new_pid_namespace() -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "PID namespaces are Linux-only",
    ))
}

/// The non-Linux counterpart to [`construct_view`], which exists so this
/// module compiles at all off Linux — every one of that function's steps
/// is a `mount(2)`, `pivot_root(2)` or `umount2(2)` call with no macOS
/// equivalent, which is the same reason [`enter_mount_namespace`] and
/// [`make_propagation_private`] already carry non-Linux fallbacks above.
///
/// It returns `Unsupported` rather than degrading to a partial view, for
/// the reason the Linux version's own doc gives: there is no
/// working-but-weaker view, so the only honest answer off Linux is "not
/// available". `up` already treats that answer as non-fatal on macOS
/// (`lifecycle::up`'s `isolate_filesystem` probe warns and proceeds
/// Seatbelt-only); this function never actually runs there, because that
/// probe is what gates the call.
#[cfg(not(target_os = "linux"))]
pub fn construct_view(
    _new_root: &std::path::Path,
    _grants: &[crate::policy::ResolvedGrant],
    _proxy_socket: Option<&std::path::Path>,
    _proc: ProcMount,
    _workspace: Option<&std::path::Path>,
    _identity: Option<&Identity>,
    _runtime: &crate::runtime::namespace::RuntimeView,
) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "filesystem views require mount namespaces, which are Linux-only; \
         this platform has no equivalent (see docs/threat-model.md)",
    ))
}
