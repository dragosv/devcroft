//! Host platform/libc detection and pre-download + post-extraction binary
//! header/ABI checks (`add-agent-packages` Task 2.1).

use std::ffi::CStr;
use std::path::{Path, PathBuf};

use object::read::elf::{ElfFile64, FileHeader as _, ProgramHeader as _};
use object::read::macho::{MachHeader as _, MachOFatFile32, MachOFatFile64, MachOFile64};

use super::AgentPackageError;
use super::recipe::{ArtifactDecl, CpuArch, LinuxLibc, OsVersion, ResolvedRecipe, object_argument};

/// Detected host OS, architecture, platform ID, and Linux libc.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostPlatform {
    pub platform_id: String,
    pub arch: CpuArch,
    pub os_version: OsVersion,
    pub linux_libc: Option<LinuxLibc>,
}

impl HostPlatform {
    /// Detects the running host's platform, CPU architecture, OS/glibc version,
    /// and Linux libc family.
    pub fn current() -> Result<Self, AgentPackageError> {
        #[cfg(target_arch = "aarch64")]
        let arch = CpuArch::Aarch64;
        #[cfg(target_arch = "x86_64")]
        let arch = CpuArch::X86_64;

        #[cfg(target_os = "macos")]
        {
            let os_version = macos_product_version()?;
            let platform_id = match arch {
                CpuArch::Aarch64 => "macos-arm64".to_string(),
                CpuArch::X86_64 => "macos-x86_64".to_string(),
            };
            Ok(Self {
                platform_id,
                arch,
                os_version,
                linux_libc: None,
            })
        }

        #[cfg(target_os = "linux")]
        {
            let (linux_libc, os_version) = linux_libc_and_version();
            let platform_id = format!("linux-{}", arch.as_str());
            Ok(Self {
                platform_id,
                arch,
                os_version,
                linux_libc: Some(linux_libc),
            })
        }

        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = arch;
            Err(AgentPackageError::Config(
                "agent packages are supported only on macOS and Linux".to_string(),
            ))
        }
    }
}

#[cfg(target_os = "macos")]
fn macos_product_version() -> Result<OsVersion, AgentPackageError> {
    let name: &CStr = c"kern.osproductversion";
    let mut len: libc::size_t = 0;
    // SAFETY: querying the byte length of `kern.osproductversion` sysctl with null buffer.
    if unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            std::ptr::null_mut(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    } != 0
        || len == 0
    {
        return Err(AgentPackageError::Backend(format!(
            "failed to query macOS kern.osproductversion: {}",
            std::io::Error::last_os_error()
        )));
    }
    let mut buf = vec![0u8; len];
    // SAFETY: `buf` has capacity `len` returned by sysctlbyname above.
    if unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        return Err(AgentPackageError::Backend(format!(
            "failed to read macOS kern.osproductversion: {}",
            std::io::Error::last_os_error()
        )));
    }
    let s = CStr::from_bytes_until_nul(&buf)
        .ok()
        .and_then(|c| c.to_str().ok())
        .or_else(|| std::str::from_utf8(&buf).ok())
        .unwrap_or("")
        .trim_end_matches('\0')
        .trim();
    OsVersion::parse(s).ok_or_else(|| {
        AgentPackageError::Backend(format!("unrecognized macOS version string {s:?}"))
    })
}

#[cfg(target_os = "linux")]
fn linux_libc_and_version() -> (LinuxLibc, OsVersion) {
    let mut buf = [0u8; 64];
    // SAFETY: `_CS_GNU_LIBC_VERSION` writes at most `buf.len()` NUL-terminated bytes on glibc.
    let len = unsafe {
        libc::confstr(
            libc::_CS_GNU_LIBC_VERSION,
            buf.as_mut_ptr().cast(),
            buf.len(),
        )
    };
    if len > 0 && len <= buf.len() {
        let bytes: &[u8] = unsafe { std::slice::from_raw_parts(buf.as_ptr(), len) };
        if let Ok(c) = CStr::from_bytes_until_nul(bytes)
            && let Ok(text) = c.to_str()
            && let Some(ver) = text.strip_prefix("glibc ").and_then(OsVersion::parse)
        {
            return (LinuxLibc::Gnu, ver);
        }
    }
    (
        LinuxLibc::Musl,
        OsVersion {
            major: 0,
            minor: 0,
            patch: 0,
        },
    )
}

/// Checks CPU architecture, libc compatibility, and minimum OS/glibc version
/// before any network fetch starts. Fails at layer `config` (exit 2).
pub fn check_host_compatibility(
    recipe: &ResolvedRecipe,
    host: &HostPlatform,
) -> Result<(), AgentPackageError> {
    if recipe.platform != host.platform_id {
        return Err(AgentPackageError::Config(format!(
            "recipe `{}` ({}) was resolved for `{}` which does not match host `{}`",
            recipe.name, recipe.version, recipe.platform, host.platform_id
        )));
    }
    for art in &recipe.artifacts {
        if art.arch != host.arch {
            return Err(AgentPackageError::Config(format!(
                "recipe `{}` ({}) artifact `{}` requires arch `{}`, host is `{}`",
                recipe.name, recipe.version, art.url, art.arch, host.arch
            )));
        }
        if let Some(decl_libc) = art.libc {
            let host_libc = host.linux_libc.ok_or_else(|| {
                AgentPackageError::Config(format!(
                    "recipe `{}` ({}) requires Linux libc `{decl_libc}`, host is `{}`",
                    recipe.name, recipe.version, host.platform_id
                ))
            })?;
            match decl_libc {
                LinuxLibc::Static => {}
                LinuxLibc::Gnu => {
                    if host_libc != LinuxLibc::Gnu {
                        return Err(AgentPackageError::Config(format!(
                            "recipe `{}` ({}) requires `gnu` libc, host uses `{host_libc}`",
                            recipe.name, recipe.version
                        )));
                    }
                    if host.os_version < art.min_os {
                        return Err(AgentPackageError::Config(format!(
                            "recipe `{}` ({}) requires glibc {}, host has glibc {}",
                            recipe.name, recipe.version, art.min_os, host.os_version
                        )));
                    }
                }
                LinuxLibc::Musl => {
                    if host_libc != LinuxLibc::Musl {
                        return Err(AgentPackageError::Config(format!(
                            "recipe `{}` ({}) requires `musl` libc, host uses `{host_libc}`",
                            recipe.name, recipe.version
                        )));
                    }
                    if host.os_version < art.min_os {
                        return Err(AgentPackageError::Config(format!(
                            "recipe `{}` ({}) requires musl {}, host has {}",
                            recipe.name, recipe.version, art.min_os, host.os_version
                        )));
                    }
                }
            }
        } else if host.os_version < art.min_os {
            return Err(AgentPackageError::Config(format!(
                "recipe `{}` ({}) requires OS >= {}, host is {}",
                recipe.name, recipe.version, art.min_os, host.os_version
            )));
        }
    }
    Ok(())
}

/// Verifies every declared entrypoint and native binary/shared object under
/// `content_root` against `recipe`'s declared arch, OS minimum, and libc.
/// Never executes any file.
pub fn verify_object_headers(
    content_root: &Path,
    recipe: &ResolvedRecipe,
) -> Result<(), AgentPackageError> {
    let canon_root = content_root
        .canonicalize()
        .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", content_root.display())))?;

    // Check every declared entrypoint resolves inside the object.
    let mut entry_paths: Vec<PathBuf> = Vec::new();
    let mut declared_entries: Vec<(&str, &str)> =
        vec![("interactive", &recipe.entrypoints.interactive[0])];
    if let Some(acp) = &recipe.entrypoints.acp {
        declared_entries.push(("acp", &acp[0]));
    }
    for (label, rel) in declared_entries {
        let joined = content_root.join(rel);
        let sym = std::fs::symlink_metadata(&joined).map_err(|e| {
            AgentPackageError::Provider(format!(
                "entrypoint `{label}` (`{rel}`) missing in object: {e}"
            ))
        })?;
        if sym.file_type().is_symlink() {
            let resolved = joined.canonicalize().map_err(|_| {
                AgentPackageError::Provider(format!(
                    "entrypoint `{label}` (`{rel}`) is a dangling symlink resolving outside its object"
                ))
            })?;
            if !resolved.starts_with(&canon_root) {
                return Err(AgentPackageError::Provider(format!(
                    "entrypoint `{label}` (`{rel}`) resolves outside its object to {}",
                    resolved.display()
                )));
            }
        }
        let canon_entry = joined.canonicalize().map_err(|e| {
            AgentPackageError::Provider(format!(
                "entrypoint `{label}` (`{rel}`) cannot resolve inside object: {e}"
            ))
        })?;
        if !canon_entry.starts_with(&canon_root) || !canon_entry.is_file() {
            return Err(AgentPackageError::Provider(format!(
                "entrypoint `{label}` (`{rel}`) does not resolve to an object file"
            )));
        }
        entry_paths.push(canon_entry);
    }

    // An `{object}/<path>` argument must name something the object holds.
    let argv_tails = std::iter::once(&recipe.entrypoints.interactive)
        .chain(recipe.entrypoints.acp.as_ref())
        .flat_map(|argv| argv.iter().skip(1));
    for rel in argv_tails.filter_map(|arg| object_argument(arg)) {
        let inside = content_root
            .join(rel)
            .canonicalize()
            .is_ok_and(|c| c.starts_with(&canon_root));
        if !inside {
            return Err(AgentPackageError::Provider(format!(
                "entrypoint argument `{{object}}/{rel}` is missing in the object or resolves outside it"
            )));
        }
    }

    // Determine effective artifact constraints per platform (typically 1 artifact;
    // when multiple exist, use matching dest or widest valid declared floor across
    // artifacts for that platform).
    let primary = &recipe.artifacts[0];
    let mut files = Vec::new();
    collect_regular_files(content_root, &mut files)?;
    files.sort();

    for path in files {
        let rel = path.strip_prefix(content_root).unwrap_or(&path);
        let rel_str = rel.to_string_lossy();
        let is_entry = path
            .canonicalize()
            .ok()
            .is_some_and(|c| entry_paths.contains(&c));
        // The artifact that put the file there: the one whose `dest` is the
        // file, else the deepest one whose `dest` directory holds it (an
        // `npm-lock` tree), else the primary.
        let matching_artifact = recipe
            .artifacts
            .iter()
            .find(|a| a.dest.as_deref() == Some(rel_str.as_ref()))
            .or_else(|| {
                recipe
                    .artifacts
                    .iter()
                    .filter(|a| a.dest.as_deref().is_some_and(|d| rel.starts_with(d)))
                    .max_by_key(|a| a.dest.as_deref().map_or(0, str::len))
            })
            .unwrap_or(primary);
        inspect_file_if_native(&path, &rel_str, is_entry, matching_artifact)?;
    }

    Ok(())
}

/// Verifies before teardown that every executable and native library in
/// `content_root` depends only on libraries inside `content_root` itself or
/// devcroft's fixed baseline system grants (never a project provider's closure
/// or host-only prefix). Fails at layer `config` naming the binary and path.
pub fn verify_agent_executable_grants(
    content_root: &Path,
    recipe: &ResolvedRecipe,
) -> Result<(), AgentPackageError> {
    let mut files = Vec::new();
    collect_regular_files(content_root, &mut files)?;
    files.sort();

    let object_basenames: std::collections::BTreeSet<String> = files
        .iter()
        .filter_map(|p| p.file_name().and_then(|n| n.to_str()).map(str::to_string))
        .collect();

    for path in &files {
        let rel = path.strip_prefix(content_root).unwrap_or(path);
        let rel_str = rel.to_string_lossy();
        let deps = crate::provider::artifacts::header_dependencies(&recipe.name, path)
            .map_err(|e| AgentPackageError::Config(format!("{rel_str}: {e}")))?;
        for needed in deps {
            if is_permitted_agent_dependency(&needed, content_root, &object_basenames) {
                continue;
            }
            return Err(AgentPackageError::Config(format!(
                "recipe `{}` ({}) executable `{rel_str}` depends on `{needed}`, outside the agent's own grants and baseline",
                recipe.name, recipe.version
            )));
        }
    }
    Ok(())
}

fn is_permitted_agent_dependency(
    needed: &str,
    content_root: &Path,
    object_basenames: &std::collections::BTreeSet<String>,
) -> bool {
    let dep_path = Path::new(needed);
    if dep_path.starts_with(content_root) {
        return true;
    }
    if let Some(base) = dep_path.file_name().and_then(|s| s.to_str())
        && (needed.starts_with("@rpath/")
            || needed.starts_with("@loader_path/")
            || needed.starts_with("@executable_path/")
            || !needed.starts_with('/'))
        && object_basenames.contains(base)
    {
        return true;
    }

    #[cfg(target_os = "macos")]
    {
        if needed.starts_with("/usr/lib/") || needed.starts_with("/System/Library/") {
            return true;
        }
    }

    #[cfg(target_os = "linux")]
    {
        const LINUX_BASELINE_LIBS: &[&str] = &[
            "ld-linux-aarch64.so.1",
            "ld-linux-x86-64.so.2",
            "ld-musl-aarch64.so.1",
            "ld-musl-x86_64.so.1",
            "libc.so.6",
            "libm.so.6",
            "libdl.so.2",
            "libpthread.so.0",
            "libstdc++.so.6",
            "libgcc_s.so.1",
            "librt.so.1",
            "libresolv.so.2",
        ];
        if let Some(base) = dep_path.file_name().and_then(|s| s.to_str())
            && LINUX_BASELINE_LIBS.contains(&base)
            && (!needed.starts_with('/')
                || needed.starts_with("/lib/")
                || needed.starts_with("/lib64/")
                || needed.starts_with("/usr/lib/"))
        {
            return true;
        }
    }

    false
}

fn collect_regular_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), AgentPackageError> {
    let entries = std::fs::read_dir(dir)
        .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", dir.display())))?;
    for entry in entries {
        let entry =
            entry.map_err(|e| AgentPackageError::Provider(format!("{}: {e}", dir.display())))?;
        let p = entry.path();
        let meta = std::fs::symlink_metadata(&p)
            .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", p.display())))?;
        if meta.is_dir() {
            collect_regular_files(&p, out)?;
        } else if meta.is_file() {
            out.push(p);
        }
    }
    Ok(())
}

fn has_native_extension(rel: &str) -> bool {
    rel.ends_with(".dylib")
        || rel.ends_with(".node")
        || rel.ends_with(".so")
        || rel.contains(".so.")
}

fn inspect_file_if_native(
    path: &Path,
    rel_label: &str,
    must_verify: bool,
    artifact: &ArtifactDecl,
) -> Result<(), AgentPackageError> {
    let data = std::fs::read(path)
        .map_err(|e| AgentPackageError::Provider(format!("{rel_label}: {e}")))?;

    if data.starts_with(b"\x7fELF") {
        return check_elf(rel_label, &data, artifact);
    }
    if data.starts_with(b"\xcf\xfa\xed\xfe") || data.starts_with(b"\xfe\xed\xfa\xcf") {
        return check_macho(rel_label, &data, artifact);
    }
    if is_universal_macho(&data) {
        return Err(AgentPackageError::Provider(format!(
            "{rel_label}: universal/fat Mach-O binary is not supported in this change"
        )));
    }
    if data.starts_with(b"\xfe\xed\xfa\xce") || data.starts_with(b"\xce\xfa\xed\xfe") {
        return Err(AgentPackageError::Provider(format!(
            "{rel_label}: 32-bit Mach-O binary is not supported"
        )));
    }
    if must_verify || has_native_extension(rel_label) {
        // Non-native scripts/shebang entrypoints must only happen if intentionally
        // packaged; if a `.so`/`.node`/`.dylib` is empty/corrupt, fail closed.
        if has_native_extension(rel_label) {
            return Err(AgentPackageError::Provider(format!(
                "{rel_label}: expected native binary (ELF/Mach-O), found unrecognized format"
            )));
        }
    }
    Ok(())
}

fn is_universal_macho(data: &[u8]) -> bool {
    if MachOFatFile32::parse(data).is_ok_and(|f| !f.arches().is_empty() && f.arches().len() <= 16) {
        return true;
    }
    if MachOFatFile64::parse(data).is_ok_and(|f| !f.arches().is_empty() && f.arches().len() <= 16) {
        return true;
    }
    false
}

fn check_macho(
    rel_label: &str,
    data: &[u8],
    artifact: &ArtifactDecl,
) -> Result<(), AgentPackageError> {
    if artifact.libc.is_some() {
        return Err(AgentPackageError::Provider(format!(
            "{rel_label}: found Mach-O binary for a Linux artifact"
        )));
    }
    let macho = MachOFile64::<object::Endianness>::parse(data)
        .map_err(|e| AgentPackageError::Provider(format!("{rel_label}: invalid Mach-O: {e}")))?;
    let endian = macho.endian();
    let expected_cputype = match artifact.arch {
        CpuArch::Aarch64 => object::macho::CPU_TYPE_ARM64,
        CpuArch::X86_64 => object::macho::CPU_TYPE_X86_64,
    };
    let got_cputype = macho.macho_header().cputype(endian);
    if got_cputype != expected_cputype {
        return Err(AgentPackageError::Provider(format!(
            "{rel_label}: Mach-O CPU type 0x{got_cputype:x} does not match declared arch `{}`",
            artifact.arch
        )));
    }

    if let Some(bv) = macho
        .build_version()
        .map_err(|e| AgentPackageError::Provider(format!("{rel_label}: {e}")))?
    {
        let minos = decode_macho_version(bv.minos.get(endian));
        if minos > artifact.min_os {
            return Err(AgentPackageError::Provider(format!(
                "{rel_label}: LC_BUILD_VERSION minos {minos} exceeds recipe declared minimum {}",
                artifact.min_os
            )));
        }
    } else {
        let mut cmds = macho
            .macho_load_commands()
            .map_err(|e| AgentPackageError::Provider(format!("{rel_label}: {e}")))?;
        while let Some(cmd) = cmds
            .next()
            .map_err(|e| AgentPackageError::Provider(format!("{rel_label}: {e}")))?
        {
            if cmd.cmd() == object::macho::LC_VERSION_MIN_MACOSX {
                let vmin: &object::macho::VersionMinCommand<object::Endianness> = cmd
                    .data()
                    .map_err(|e| AgentPackageError::Provider(format!("{rel_label}: {e}")))?;
                let minos = decode_macho_version(vmin.version.get(endian));
                if minos > artifact.min_os {
                    return Err(AgentPackageError::Provider(format!(
                        "{rel_label}: LC_VERSION_MIN minos {minos} exceeds recipe declared minimum {}",
                        artifact.min_os
                    )));
                }
            }
        }
    }
    Ok(())
}

fn decode_macho_version(raw: u32) -> OsVersion {
    OsVersion {
        major: (raw >> 16) & 0xffff,
        minor: (raw >> 8) & 0xff,
        patch: raw & 0xff,
    }
}

fn check_elf(
    rel_label: &str,
    data: &[u8],
    artifact: &ArtifactDecl,
) -> Result<(), AgentPackageError> {
    let Some(decl_libc) = artifact.libc else {
        return Err(AgentPackageError::Provider(format!(
            "{rel_label}: found ELF binary for a non-Linux artifact"
        )));
    };
    let elf = ElfFile64::<object::Endianness>::parse(data)
        .map_err(|e| AgentPackageError::Provider(format!("{rel_label}: invalid ELF: {e}")))?;
    let endian = elf.endian();
    let expected_machine = match artifact.arch {
        CpuArch::Aarch64 => object::elf::EM_AARCH64,
        CpuArch::X86_64 => object::elf::EM_X86_64,
    };
    let got_machine = elf.elf_header().e_machine(endian);
    if got_machine != expected_machine {
        return Err(AgentPackageError::Provider(format!(
            "{rel_label}: ELF e_machine {got_machine} does not match declared arch `{}`",
            artifact.arch
        )));
    }

    let mut interp: Option<String> = None;
    for ph in elf.elf_program_headers() {
        if let Some(raw_interp) = ph
            .interpreter(endian, data)
            .map_err(|e| AgentPackageError::Provider(format!("{rel_label}: {e}")))?
        {
            let s = std::str::from_utf8(raw_interp).map_err(|e| {
                AgentPackageError::Provider(format!("{rel_label}: invalid PT_INTERP: {e}"))
            })?;
            interp = Some(s.to_string());
        }
    }

    match decl_libc {
        LinuxLibc::Static => {
            if let Some(ref i) = interp {
                return Err(AgentPackageError::Provider(format!(
                    "{rel_label}: declared static libc but requires interpreter `{i}`"
                )));
            }
        }
        LinuxLibc::Musl => {
            if let Some(ref i) = interp
                && !i.contains("musl")
            {
                return Err(AgentPackageError::Provider(format!(
                    "{rel_label}: declared musl libc but requires non-musl interpreter `{i}`"
                )));
            }
        }
        LinuxLibc::Gnu => {
            if let Some(ref i) = interp
                && i.contains("musl")
            {
                return Err(AgentPackageError::Provider(format!(
                    "{rel_label}: declared gnu libc but requires musl interpreter `{i}`"
                )));
            }
        }
    }

    let sections = elf.elf_section_table();
    let mut max_glibc: Option<OsVersion> = None;
    if let Some((mut verneeds, strtab_idx)) = sections
        .gnu_verneed(endian, data)
        .map_err(|e| AgentPackageError::Provider(format!("{rel_label}: {e}")))?
    {
        let strings = sections
            .strings(endian, data, strtab_idx)
            .map_err(|e| AgentPackageError::Provider(format!("{rel_label}: {e}")))?;
        while let Some((_, mut vernauxs)) = verneeds
            .next()
            .map_err(|e| AgentPackageError::Provider(format!("{rel_label}: {e}")))?
        {
            while let Some(aux) = vernauxs
                .next()
                .map_err(|e| AgentPackageError::Provider(format!("{rel_label}: {e}")))?
            {
                let name = aux
                    .name(endian, strings)
                    .map_err(|e| AgentPackageError::Provider(format!("{rel_label}: {e}")))?;
                if let Ok(text) = std::str::from_utf8(name)
                    && let Some(ver_str) = text.strip_prefix("GLIBC_")
                    && let Some(ver) = OsVersion::parse(ver_str)
                {
                    max_glibc = Some(match max_glibc {
                        Some(cur) if cur >= ver => cur,
                        _ => ver,
                    });
                }
            }
        }
    }

    if let Some(req_glibc) = max_glibc {
        if decl_libc != LinuxLibc::Gnu {
            return Err(AgentPackageError::Provider(format!(
                "{rel_label}: requires GLIBC_{req_glibc} despite declared libc `{decl_libc}`"
            )));
        }
        if req_glibc > artifact.min_os {
            return Err(AgentPackageError::Provider(format!(
                "{rel_label}: requires GLIBC_{req_glibc}, exceeding declared minimum glibc {}",
                artifact.min_os
            )));
        }
    }

    let _ = object::Endianness::Little;
    Ok(())
}
