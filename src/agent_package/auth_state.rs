//! Symlink-safe inspection and removal of declared per-auth-mode state under
//! sandbox `HOME` using `O_NOFOLLOW` directory descriptors and atomic `renameat`
//! (`add-agent-packages` Task 2.4b).

use std::collections::BTreeMap;
use std::ffi::{CStr, CString, OsStr};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path};

use serde_json::Value;

use super::AgentPackageError;
use super::recipe::AuthStateDecl;

/// Declared auth state entries currently present inside sandbox `HOME`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FoundAuthState {
    pub present_paths: Vec<String>,
    pub present_json_keys: Vec<String>,
}

impl FoundAuthState {
    /// Returns `true` if any declared path or JSON key was found.
    pub fn any_present(&self) -> bool {
        !self.present_paths.is_empty() || !self.present_json_keys.is_empty()
    }
}

/// Checks whether a same-recipe auth mode transition may proceed without
/// leaving prior auth state behind, refusing at layer `config` unless
/// `--drop-auth-state` is passed and stripping ONLY the declared `paths` and
/// `json_keys` via `O_NOFOLLOW` + atomic `renameat` when it is.
pub fn enforce_or_drop_auth_state(
    sandbox_home: &Path,
    recipe: &str,
    old_mode: &str,
    new_mode: &str,
    old_state: Option<&AuthStateDecl>,
    drop_auth_state: bool,
) -> Result<FoundAuthState, AgentPackageError> {
    let Some(decl) = old_state else {
        return Ok(FoundAuthState::default());
    };
    if !sandbox_home.exists() {
        return Ok(FoundAuthState::default());
    }
    let home_dir = NoFollowDir::open_root(sandbox_home)?;
    let found = inspect_with_dir(&home_dir, decl)?;
    if !found.any_present() {
        return Ok(found);
    }

    if !drop_auth_state {
        let mut details = Vec::new();
        for p in &found.present_paths {
            details.push(format!("path `{p}`"));
        }
        for jk in &found.present_json_keys {
            details.push(format!("json_key `{jk}`"));
        }
        return Err(AgentPackageError::Config(format!(
            "cannot switch `{recipe}` from auth mode `{old_mode}` to `{new_mode}` while prior auth state exists ({}); pass `--drop-auth-state --yes` to remove only that declared state",
            details.join(", ")
        )));
    }

    drop_declared_state(&home_dir, decl)?;
    Ok(found)
}

/// Read-only inspection of declared auth state inside `sandbox_home` using
/// `O_NOFOLLOW` traversal (never follows symlinks).
pub fn inspect_auth_state(
    sandbox_home: &Path,
    decl: &AuthStateDecl,
) -> Result<FoundAuthState, AgentPackageError> {
    if !sandbox_home.exists() {
        return Ok(FoundAuthState::default());
    }
    let home_dir = NoFollowDir::open_root(sandbox_home)?;
    inspect_with_dir(&home_dir, decl)
}

fn inspect_with_dir(
    home_dir: &NoFollowDir,
    decl: &AuthStateDecl,
) -> Result<FoundAuthState, AgentPackageError> {
    let mut found = FoundAuthState::default();
    for rel in &decl.paths {
        if home_dir.entry_exists(rel)? {
            found.present_paths.push(rel.clone());
        }
    }

    let mut by_file: BTreeMap<&str, Vec<(&str, &str)>> = BTreeMap::new();
    for spec in &decl.json_keys {
        if let Some((rel, ptr)) = spec.split_once('#') {
            by_file.entry(rel).or_default().push((spec, ptr));
        }
    }
    for (rel, keys) in by_file {
        let Some((json_val, _mode)) = home_dir.read_json_if_present(rel)? else {
            continue;
        };
        for (full_spec, pointer) in keys {
            if json_pointer_exists(&json_val, pointer) {
                found.present_json_keys.push(full_spec.to_string());
            }
        }
    }

    Ok(found)
}

fn drop_declared_state(
    home_dir: &NoFollowDir,
    decl: &AuthStateDecl,
) -> Result<(), AgentPackageError> {
    let mut by_file: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for spec in &decl.json_keys {
        if let Some((rel, ptr)) = spec.split_once('#') {
            by_file.entry(rel).or_default().push(ptr);
        }
    }
    for (rel, pointers) in by_file {
        let Some((mut json_val, mode)) = home_dir.read_json_if_present(rel)? else {
            continue;
        };
        let mut changed = false;
        for pointer in pointers {
            if remove_json_pointer(&mut json_val, pointer)? {
                changed = true;
            }
        }
        if changed {
            let mut bytes = serde_json::to_vec_pretty(&json_val)
                .map_err(|e| AgentPackageError::Config(format!("{rel}: {e}")))?;
            bytes.push(b'\n');
            home_dir.write_atomic(rel, &bytes, mode)?;
        }
    }

    for rel in &decl.paths {
        home_dir.remove_path(rel)?;
    }
    Ok(())
}

fn parse_pointer_segments(pointer: &str) -> Result<Vec<String>, AgentPackageError> {
    if !pointer.starts_with('/') || pointer.len() <= 1 {
        return Err(AgentPackageError::Config(format!(
            "invalid JSON pointer {pointer:?}"
        )));
    }
    Ok(pointer[1..]
        .split('/')
        .map(|s| s.replace("~1", "/").replace("~0", "~"))
        .collect())
}

fn json_pointer_exists(root: &Value, pointer: &str) -> bool {
    let Ok(segs) = parse_pointer_segments(pointer) else {
        return false;
    };
    let mut cur = root;
    for seg in &segs {
        match cur {
            Value::Object(map) => {
                let Some(next) = map.get(seg) else {
                    return false;
                };
                cur = next;
            }
            _ => return false,
        }
    }
    true
}

fn remove_json_pointer(root: &mut Value, pointer: &str) -> Result<bool, AgentPackageError> {
    let segs = parse_pointer_segments(pointer)?;
    let (leaf, parents) = segs
        .split_last()
        .ok_or_else(|| AgentPackageError::Config(format!("empty JSON pointer {pointer:?}")))?;
    let mut cur = root;
    for seg in parents {
        match cur {
            Value::Object(map) => match map.get_mut(seg) {
                Some(next) => cur = next,
                None => return Ok(false),
            },
            _ => {
                return Err(AgentPackageError::Config(format!(
                    "JSON pointer `{pointer}` traverses non-object container"
                )));
            }
        }
    }
    match cur {
        Value::Object(map) => Ok(map.remove(leaf).is_some()),
        _ => Err(AgentPackageError::Config(format!(
            "JSON pointer `{pointer}` target parent is not a JSON object"
        ))),
    }
}

struct NoFollowDir(OwnedFd);

impl NoFollowDir {
    fn open_root(path: &Path) -> Result<Self, AgentPackageError> {
        let c_path = to_cstr(path.as_os_str())?;
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: `c_path` is NUL-terminated; O_NOFOLLOW ensures `sandbox_home` itself is not a symlink.
        let rc = unsafe { libc::open(c_path.as_ptr(), flags) };
        if rc < 0 {
            let e = std::io::Error::last_os_error();
            return Err(AgentPackageError::Config(format!(
                "{}: refused (must be a real directory, not a symlink): {e}",
                path.display()
            )));
        }
        // SAFETY: `rc` is a newly opened directory descriptor owned exclusively here.
        Ok(Self(unsafe { OwnedFd::from_raw_fd(rc) }))
    }

    fn open_child_dir(
        &self,
        comp: &str,
        full_rel: &str,
    ) -> Result<Option<Self>, AgentPackageError> {
        let cname = to_cstr(OsStr::new(comp))?;
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: `self.0` is a live directory fd and `cname` is a single NUL-terminated component.
        let rc = unsafe { libc::openat(self.0.as_raw_fd(), cname.as_ptr(), flags) };
        if rc < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::NotFound {
                return Ok(None);
            }
            return Err(AgentPackageError::Config(format!(
                "{full_rel}: symlinked or non-directory component refused: {e}"
            )));
        }
        // SAFETY: `rc` is a newly opened directory descriptor owned exclusively here.
        Ok(Some(Self(unsafe { OwnedFd::from_raw_fd(rc) })))
    }

    fn walk_parent(&self, rel: &str) -> Result<Option<(Self, String)>, AgentPackageError> {
        let comps = split_rel(rel)?;
        let (leaf, parents) = comps
            .split_last()
            .ok_or_else(|| AgentPackageError::Config(format!("empty relative path {rel:?}")))?;
        let mut cur = self.dup_dir(rel)?;
        for part in parents {
            let Some(next) = cur.open_child_dir(part, rel)? else {
                return Ok(None);
            };
            cur = next;
        }
        Ok(Some((cur, (*leaf).to_string())))
    }

    fn dup_dir(&self, label: &str) -> Result<Self, AgentPackageError> {
        // SAFETY: `self.0` is a valid open directory fd; F_DUPFD_CLOEXEC duplicates it safely.
        let fd = unsafe { libc::fcntl(self.0.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
        if fd < 0 {
            return Err(AgentPackageError::Config(format!(
                "{label}: {}",
                std::io::Error::last_os_error()
            )));
        }
        // SAFETY: `fd` was returned by fcntl(F_DUPFD_CLOEXEC).
        Ok(Self(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    fn fstatat_leaf(
        &self,
        leaf: &str,
        full_rel: &str,
    ) -> Result<Option<libc::stat>, AgentPackageError> {
        let cname = to_cstr(OsStr::new(leaf))?;
        let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `self.0` is a live dir fd, `cname` is NUL-terminated, and AT_SYMLINK_NOFOLLOW avoids following links.
        let rc = unsafe {
            libc::fstatat(
                self.0.as_raw_fd(),
                cname.as_ptr(),
                st.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if rc < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::NotFound {
                return Ok(None);
            }
            return Err(AgentPackageError::Config(format!("{full_rel}: {e}")));
        }
        // SAFETY: `fstatat` succeeded and initialized `st`.
        let st = unsafe { st.assume_init() };
        if (st.st_mode & libc::S_IFMT) == libc::S_IFLNK {
            return Err(AgentPackageError::Config(format!(
                "{full_rel}: refused symlink target inside sandbox HOME"
            )));
        }
        Ok(Some(st))
    }

    fn entry_exists(&self, rel: &str) -> Result<bool, AgentPackageError> {
        let Some((parent, leaf)) = self.walk_parent(rel)? else {
            return Ok(false);
        };
        Ok(parent.fstatat_leaf(&leaf, rel)?.is_some())
    }

    fn read_json_if_present(&self, rel: &str) -> Result<Option<(Value, u32)>, AgentPackageError> {
        let Some((parent, leaf)) = self.walk_parent(rel)? else {
            return Ok(None);
        };
        let Some(st) = parent.fstatat_leaf(&leaf, rel)? else {
            return Ok(None);
        };
        if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return Err(AgentPackageError::Config(format!(
                "{rel}: expected regular file for json_key update"
            )));
        }
        let cname = to_cstr(OsStr::new(&leaf))?;
        let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
        // SAFETY: `parent.0` is a live dir fd and `cname` is NUL-terminated.
        let fd = unsafe { libc::openat(parent.0.as_raw_fd(), cname.as_ptr(), flags) };
        if fd < 0 {
            let e = std::io::Error::last_os_error();
            return Err(AgentPackageError::Config(format!("{rel}: {e}")));
        }
        // SAFETY: `fd` was opened above.
        let mut file = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
        let mut text = String::new();
        file.read_to_string(&mut text)
            .map_err(|e| AgentPackageError::Config(format!("{rel}: reading JSON: {e}")))?;
        let val: Value = serde_json::from_str(&text)
            .map_err(|e| AgentPackageError::Config(format!("{rel}: malformed JSON: {e}")))?;
        if !val.is_object() {
            return Err(AgentPackageError::Config(format!(
                "{rel}: expected JSON object at document root"
            )));
        }
        Ok(Some((val, u32::from(st.st_mode) & 0o777)))
    }

    fn write_atomic(&self, rel: &str, bytes: &[u8], mode: u32) -> Result<(), AgentPackageError> {
        let Some((parent, leaf)) = self.walk_parent(rel)? else {
            return Err(AgentPackageError::Config(format!(
                "{rel}: parent directory missing"
            )));
        };
        let tmp_name = format!(
            ".{leaf}.tmp.{}.{:x}",
            std::process::id(),
            rand::random::<u64>()
        );
        let ctmp = to_cstr(OsStr::new(&tmp_name))?;
        let cleaf = to_cstr(OsStr::new(&leaf))?;
        let flags =
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: `parent.0` is a live dir fd and `O_EXCL | O_NOFOLLOW` creates a brand-new regular file.
        let fd = unsafe {
            libc::openat(
                parent.0.as_raw_fd(),
                ctmp.as_ptr(),
                flags,
                (mode | 0o600) as libc::c_uint,
            )
        };
        if fd < 0 {
            return Err(AgentPackageError::Config(format!(
                "{rel}: creating atomic temp file: {}",
                std::io::Error::last_os_error()
            )));
        }
        // SAFETY: `fd` was just returned by `openat`.
        let mut file = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
        if let Err(e) = file.write_all(bytes).and_then(|()| file.flush()) {
            // SAFETY: unlinking temp file inside `parent`.
            unsafe { libc::unlinkat(parent.0.as_raw_fd(), ctmp.as_ptr(), 0) };
            return Err(AgentPackageError::Config(format!(
                "{rel}: writing temp: {e}"
            )));
        }
        // SAFETY: atomic rename inside the same `O_NOFOLLOW` parent descriptor.
        if unsafe {
            libc::renameat(
                parent.0.as_raw_fd(),
                ctmp.as_ptr(),
                parent.0.as_raw_fd(),
                cleaf.as_ptr(),
            )
        } != 0
        {
            let e = std::io::Error::last_os_error();
            // SAFETY: clean up orphaned temp file on rename error.
            unsafe { libc::unlinkat(parent.0.as_raw_fd(), ctmp.as_ptr(), 0) };
            return Err(AgentPackageError::Config(format!("{rel}: renameat: {e}")));
        }
        Ok(())
    }

    fn remove_path(&self, rel: &str) -> Result<(), AgentPackageError> {
        let Some((parent, leaf)) = self.walk_parent(rel)? else {
            return Ok(());
        };
        let Some(st) = parent.fstatat_leaf(&leaf, rel)? else {
            return Ok(());
        };
        let cname = to_cstr(OsStr::new(&leaf))?;
        if (st.st_mode & libc::S_IFMT) == libc::S_IFDIR {
            let Some(child_dir) = parent.open_child_dir(&leaf, rel)? else {
                return Ok(());
            };
            child_dir.empty_recursive(rel)?;
            // SAFETY: removing now-empty directory under `parent`.
            if unsafe { libc::unlinkat(parent.0.as_raw_fd(), cname.as_ptr(), libc::AT_REMOVEDIR) }
                != 0
            {
                let e = std::io::Error::last_os_error();
                if e.kind() != std::io::ErrorKind::NotFound {
                    return Err(AgentPackageError::Config(format!("{rel}: {e}")));
                }
            }
        } else {
            // SAFETY: removing regular file under `parent` without following symlinks.
            if unsafe { libc::unlinkat(parent.0.as_raw_fd(), cname.as_ptr(), 0) } != 0 {
                let e = std::io::Error::last_os_error();
                if e.kind() != std::io::ErrorKind::NotFound {
                    return Err(AgentPackageError::Config(format!("{rel}: {e}")));
                }
            }
        }
        Ok(())
    }

    fn empty_recursive(&self, rel: &str) -> Result<(), AgentPackageError> {
        for name in self.names(rel)? {
            let name_str = name.to_string_lossy();
            let sub_rel = format!("{rel}/{name_str}");
            let Some(st) = self.fstatat_leaf(&name_str, &sub_rel)? else {
                continue;
            };
            if (st.st_mode & libc::S_IFMT) == libc::S_IFDIR {
                if let Some(sub) = self.open_child_dir(&name_str, &sub_rel)? {
                    sub.empty_recursive(&sub_rel)?;
                }
                // SAFETY: removing now-empty subdirectory inside `self`.
                if unsafe { libc::unlinkat(self.0.as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR) }
                    != 0
                {
                    return Err(AgentPackageError::Config(format!(
                        "{sub_rel}: {}",
                        std::io::Error::last_os_error()
                    )));
                }
            } else {
                // SAFETY: unlinking non-directory file inside `self`.
                if unsafe { libc::unlinkat(self.0.as_raw_fd(), name.as_ptr(), 0) } != 0 {
                    return Err(AgentPackageError::Config(format!(
                        "{sub_rel}: {}",
                        std::io::Error::last_os_error()
                    )));
                }
            }
        }
        Ok(())
    }

    fn names(&self, rel: &str) -> Result<Vec<CString>, AgentPackageError> {
        let mut out = Vec::new();
        // SAFETY: duplicating directory fd for `fdopendir`/`readdir`/`closedir`; closedir frees the dup fd.
        unsafe {
            let fd = libc::openat(
                self.0.as_raw_fd(),
                c".".as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            );
            if fd < 0 {
                return Err(AgentPackageError::Config(format!(
                    "{rel}: {}",
                    std::io::Error::last_os_error()
                )));
            }
            let stream = libc::fdopendir(fd);
            if stream.is_null() {
                let e = std::io::Error::last_os_error();
                libc::close(fd);
                return Err(AgentPackageError::Config(format!("{rel}: {e}")));
            }
            loop {
                let entry = libc::readdir(stream);
                if entry.is_null() {
                    break;
                }
                let name = CStr::from_ptr((*entry).d_name.as_ptr()).to_owned();
                if name.as_bytes() != b"." && name.as_bytes() != b".." {
                    out.push(name);
                }
            }
            libc::closedir(stream);
        }
        Ok(out)
    }
}

fn split_rel(rel: &str) -> Result<Vec<&str>, AgentPackageError> {
    let mut parts = Vec::new();
    for comp in Path::new(rel).components() {
        match comp {
            Component::Normal(p) => {
                let s = p.to_str().ok_or_else(|| {
                    AgentPackageError::Config(format!("non-UTF8 path in {rel:?}"))
                })?;
                parts.push(s);
            }
            _ => {
                return Err(AgentPackageError::Config(format!(
                    "unsafe path {rel:?} must be relative with normal components only"
                )));
            }
        }
    }
    if parts.is_empty() {
        return Err(AgentPackageError::Config(format!("empty path {rel:?}")));
    }
    Ok(parts)
}

fn to_cstr(os: &OsStr) -> Result<CString, AgentPackageError> {
    CString::new(os.as_bytes())
        .map_err(|_| AgentPackageError::Config("NUL byte in path component".to_string()))
}
