//! Safe non-executing extraction for `single-binary` and `archive` (`tar.gz`,
//! `zip`) layouts with bounded entry count, expanded size, per-entry/total
//! expansion ratios, and traversal/link-escape rejection.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use flate2::read::{DeflateDecoder, GzDecoder};

use super::AgentPackageError;
use super::recipe::{ArchiveFormat, ArtifactDecl, Layout, NODE_TARBALL_FILES};

/// Safety bounds enforced during extraction before publication.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExtractLimits {
    pub max_entries: usize,
    pub max_expanded_bytes: u64,
    pub max_entry_ratio: u64,
    pub max_total_ratio: u64,
    /// Minimum expanded bytes per entry (or archive) before enforcing compression ratios,
    /// so small legitimate metadata files never trigger false positives.
    pub ratio_grace_bytes: u64,
}

impl Default for ExtractLimits {
    fn default() -> Self {
        Self {
            max_entries: 20_000,
            max_expanded_bytes: 1024 * 1024 * 1024,
            max_entry_ratio: 100,
            max_total_ratio: 100,
            ratio_grace_bytes: 64 * 1024,
        }
    }
}

/// Extracts `payload` for `artifact` into `staging_content` without executing
/// anything from the payload.
pub fn extract_artifact(
    artifact: &ArtifactDecl,
    payload: &Path,
    staging_content: &Path,
    limits: ExtractLimits,
) -> Result<(), AgentPackageError> {
    std::fs::create_dir_all(staging_content)
        .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", staging_content.display())))?;
    let canon_root = staging_content
        .canonicalize()
        .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", staging_content.display())))?;

    let target_root = match &artifact.dest {
        Some(rel) if matches!(artifact.layout, Layout::Archive(_)) => {
            let comps = validate_rel_components(rel, false)?;
            let mut dir = canon_root.clone();
            for c in comps {
                dir.push(c);
            }
            std::fs::create_dir_all(&dir)
                .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", dir.display())))?;
            dir.canonicalize()
                .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", dir.display())))?
        }
        _ => canon_root.clone(),
    };

    match artifact.layout {
        Layout::SingleBinary => {
            let dest_rel = artifact.dest.as_deref().ok_or_else(|| {
                AgentPackageError::Config("single-binary artifact is missing `dest`".to_string())
            })?;
            extract_single_binary(payload, &canon_root, dest_rel, limits)?;
        }
        Layout::Archive(ArchiveFormat::TarGz) => {
            extract_tar_gz(
                payload,
                &canon_root,
                &target_root,
                limits,
                TarSelection::Archive(&artifact.omit_files),
            )?;
        }
        Layout::NodeTarball => {
            let dest = artifact.dest.as_deref().ok_or_else(|| {
                AgentPackageError::Config("node-tarball artifact is missing `dest`".to_string())
            })?;
            extract_node_tarball(payload, &canon_root, dest, limits)?;
        }
        Layout::NpmLock => {
            return Err(AgentPackageError::Config(
                "an npm-lock artifact is unpacked one package at a time (`extract_npm_package`)"
                    .to_string(),
            ));
        }
        Layout::Archive(ArchiveFormat::Zip) => {
            extract_zip(payload, &canon_root, &target_root, limits)?;
        }
    }

    verify_extracted_tree(&canon_root)?;
    Ok(())
}

fn extract_single_binary(
    payload: &Path,
    canon_root: &Path,
    dest_rel: &str,
    limits: ExtractLimits,
) -> Result<(), AgentPackageError> {
    let comps = validate_rel_components(dest_rel, false)?;
    if limits.max_entries < 1 {
        return Err(AgentPackageError::Provider(
            "extraction exceeded maximum entry count (0)".to_string(),
        ));
    }
    let dest = join_no_symlink_dirs(canon_root, &comps, true)?;
    let mut src = File::open(payload)
        .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", payload.display())))?;
    let mut out = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o755)
        .open(&dest)
        .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", dest.display())))?;
    let mut buf = [0u8; 64 * 1024];
    let mut written: u64 = 0;
    loop {
        let n = src
            .read(&mut buf)
            .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", payload.display())))?;
        if n == 0 {
            break;
        }
        written += n as u64;
        if written > limits.max_expanded_bytes {
            return Err(AgentPackageError::Provider(format!(
                "extraction exceeded expanded size limit ({} bytes)",
                limits.max_expanded_bytes
            )));
        }
        out.write_all(&buf[..n])
            .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", dest.display())))?;
    }
    out.flush()
        .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", dest.display())))?;
    std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o755))
        .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", dest.display())))?;
    Ok(())
}

struct SharedCounterReader<R> {
    inner: R,
    count: Arc<AtomicU64>,
}

impl<R: Read> Read for SharedCounterReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.count.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

struct ExtractTracker {
    limits: ExtractLimits,
    entries: usize,
    total_expanded: u64,
    compressed_counter: Arc<AtomicU64>,
}

impl ExtractTracker {
    fn new(limits: ExtractLimits, compressed_counter: Arc<AtomicU64>) -> Self {
        Self {
            limits,
            entries: 0,
            total_expanded: 0,
            compressed_counter,
        }
    }

    fn count_entry(&mut self, name: &str) -> Result<(), AgentPackageError> {
        self.entries += 1;
        if self.entries > self.limits.max_entries {
            return Err(AgentPackageError::Provider(format!(
                "archive extraction exceeded max_entries limit ({}) at `{name}`",
                self.limits.max_entries
            )));
        }
        Ok(())
    }

    fn account_bytes(
        &mut self,
        name: &str,
        entry_written: u64,
        entry_compressed_baseline: u64,
        entry_compressed_hint: Option<u64>,
        delta: u64,
    ) -> Result<(), AgentPackageError> {
        self.total_expanded = self.total_expanded.checked_add(delta).ok_or_else(|| {
            AgentPackageError::Provider("archive expanded size overflow".to_string())
        })?;
        if self.total_expanded > self.limits.max_expanded_bytes {
            return Err(AgentPackageError::Provider(format!(
                "archive extraction exceeded max_expanded_bytes limit ({}) at `{name}`",
                self.limits.max_expanded_bytes
            )));
        }
        let total_comp = self.compressed_counter.load(Ordering::Relaxed);
        let entry_comp = entry_compressed_hint.unwrap_or_else(|| {
            total_comp
                .saturating_sub(entry_compressed_baseline)
                .max(total_comp.min(8192))
        });

        if entry_written > self.limits.ratio_grace_bytes {
            let denom = entry_comp.max(1);
            if entry_written / denom > self.limits.max_entry_ratio {
                return Err(AgentPackageError::Provider(format!(
                    "archive entry `{name}` exceeded max_entry_ratio limit ({}:1)",
                    self.limits.max_entry_ratio
                )));
            }
        }
        if self.total_expanded > self.limits.ratio_grace_bytes {
            let denom = total_comp.max(1);
            if self.total_expanded / denom > self.limits.max_total_ratio {
                return Err(AgentPackageError::Provider(format!(
                    "archive extraction exceeded max_total_ratio limit ({}:1)",
                    self.limits.max_total_ratio
                )));
            }
        }
        Ok(())
    }
}

/// Unpacks one npm package tarball (`payload`, already verified) into
/// `staging_content/<package_dir>`, dropping the tarball's first path
/// component as npm does (`package/` by convention). Links may not leave
/// the package's directory. Nothing from the package runs.
pub fn extract_npm_package(
    payload: &Path,
    staging_content: &Path,
    package_dir: &str,
    limits: ExtractLimits,
) -> Result<(), AgentPackageError> {
    std::fs::create_dir_all(staging_content)
        .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", staging_content.display())))?;
    let canon_root = staging_content
        .canonicalize()
        .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", staging_content.display())))?;
    let comps = validate_rel_components(package_dir, true)?;
    let target = join_no_symlink_dirs(&canon_root, &comps, false)?;
    std::fs::create_dir_all(&target)
        .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", target.display())))?;
    let target = target
        .canonicalize()
        .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", target.display())))?;
    if !target.starts_with(&canon_root) {
        return Err(AgentPackageError::Provider(format!(
            "npm package directory `{package_dir}` leaves the object"
        )));
    }
    // Links resolve inside the package's own directory, not the whole object.
    extract_tar_gz(payload, &target, &target, limits, TarSelection::BelowTop)
}

/// Unpacks a nodejs.org tarball's [`NODE_TARBALL_FILES`] into `dest`, and
/// nothing else of it. Each must be there as a regular file.
fn extract_node_tarball(
    payload: &Path,
    canon_root: &Path,
    dest: &str,
    limits: ExtractLimits,
) -> Result<(), AgentPackageError> {
    let comps = validate_rel_components(dest, true)?;
    let target = join_no_symlink_dirs(canon_root, &comps, false)?;
    std::fs::create_dir_all(&target)
        .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", target.display())))?;
    extract_tar_gz(
        payload,
        &target,
        &target,
        limits,
        TarSelection::FilesBelowTop(NODE_TARBALL_FILES),
    )?;
    for file in NODE_TARBALL_FILES {
        let regular = target
            .join(file)
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_file());
        if !regular {
            return Err(AgentPackageError::Provider(format!(
                "node-tarball has no regular file `{file}` below its top directory"
            )));
        }
    }
    Ok(())
}

/// Which entries of a tarball are unpacked, and under what name.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TarSelection<'a> {
    /// Entries by their own paths, except explicitly omitted regular files.
    Archive(&'a [String]),
    /// Every entry, without its first path component.
    BelowTop,
    /// Only these files, named without the first path component.
    FilesBelowTop(&'static [&'static str]),
}

/// Drops a tar path's first component (npm's `package/`); `None` for the
/// top directory itself or an entry beside it.
fn strip_first_component(name: &str) -> Option<&str> {
    match name.split_once('/') {
        Some((_, rest)) if !rest.trim_start_matches('/').is_empty() => {
            Some(rest.trim_start_matches('/'))
        }
        _ => None,
    }
}

fn extract_tar_gz(
    payload: &Path,
    canon_root: &Path,
    target_root: &Path,
    limits: ExtractLimits,
    select: TarSelection<'_>,
) -> Result<(), AgentPackageError> {
    let strip_first = !matches!(select, TarSelection::Archive(_));
    let file = File::open(payload)
        .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", payload.display())))?;
    let counter = Arc::new(AtomicU64::new(0));
    let counted = SharedCounterReader {
        inner: BufReader::new(file),
        count: Arc::clone(&counter),
    };
    let mut decoder = GzDecoder::new(counted);
    let mut tracker = ExtractTracker::new(limits, counter);

    let mut global_pax: BTreeMap<String, String> = BTreeMap::new();
    let mut next_pax: BTreeMap<String, String> = BTreeMap::new();
    let mut gnu_long_name: Option<String> = None;
    let mut gnu_long_link: Option<String> = None;
    let mut deferred_dirs: Vec<(PathBuf, u32)> = Vec::new();
    let mut zero_blocks = 0usize;
    let mut omitted = BTreeSet::new();

    loop {
        let mut header = [0u8; 512];
        if !read_tar_header_block(&mut decoder, &mut header)? {
            break;
        }
        if header.iter().all(|&b| b == 0) {
            zero_blocks += 1;
            if zero_blocks >= 2 {
                break;
            }
            continue;
        }
        zero_blocks = 0;
        verify_tar_checksum(&header)?;

        let typeflag = header[156];
        let raw_mode = parse_tar_num(&header[100..108])? as u32;
        let mut size = parse_tar_num(&header[124..136])?;
        let mut name = extract_tar_path_field(&header)?;
        let mut linkname = parse_tar_cstr(&header[157..257]);

        if let Some(v) = global_pax.get("path") {
            name = v.clone();
        }
        if let Some(v) = global_pax.get("linkpath") {
            linkname = v.clone();
        }
        if let Some(v) = next_pax.get("path") {
            name = v.clone();
        }
        if let Some(v) = next_pax.get("linkpath") {
            linkname = v.clone();
        }
        if let Some(v) = next_pax.get("size") {
            size = v.parse::<u64>().map_err(|_| {
                AgentPackageError::Provider(format!("invalid PAX size `{v}` in `{name}`"))
            })?;
        }
        if let Some(long) = gnu_long_name.take() {
            name = long;
        }
        if let Some(long) = gnu_long_link.take() {
            linkname = long;
        }
        next_pax.clear();

        match typeflag {
            b'x' => {
                let data =
                    read_tar_metadata_payload(&mut decoder, size, limits.max_expanded_bytes)?;
                next_pax = parse_pax_records(&data)?;
                continue;
            }
            b'g' => {
                let data =
                    read_tar_metadata_payload(&mut decoder, size, limits.max_expanded_bytes)?;
                global_pax.extend(parse_pax_records(&data)?);
                continue;
            }
            b'L' => {
                let data =
                    read_tar_metadata_payload(&mut decoder, size, limits.max_expanded_bytes)?;
                gnu_long_name = Some(
                    String::from_utf8(trim_trailing_nul(&data).to_vec()).map_err(|_| {
                        AgentPackageError::Provider("non-UTF8 GNU tar longname".to_string())
                    })?,
                );
                continue;
            }
            b'K' => {
                let data =
                    read_tar_metadata_payload(&mut decoder, size, limits.max_expanded_bytes)?;
                gnu_long_link = Some(
                    String::from_utf8(trim_trailing_nul(&data).to_vec()).map_err(|_| {
                        AgentPackageError::Provider("non-UTF8 GNU tar longlink".to_string())
                    })?,
                );
                continue;
            }
            b'0' | b'\0' | b'5' | b'2' | b'1' => {}
            other => {
                return Err(AgentPackageError::Provider(format!(
                    "archive entry `{name}` has unsupported or special tar type `{}`",
                    char::from(other).escape_default()
                )));
            }
        }

        if raw_mode & 0o6000 != 0 {
            return Err(AgentPackageError::Provider(format!(
                "archive entry `{name}` has setuid/setgid permissions (0o{raw_mode:o})"
            )));
        }

        let clean_name = name.strip_prefix("./").unwrap_or(&name);
        let clean_name = if strip_first {
            match strip_first_component(clean_name) {
                Some(rest) => rest,
                // The top directory itself: nothing to create.
                None if typeflag == b'5' && size == 0 => continue,
                None => {
                    return Err(AgentPackageError::Provider(format!(
                        "tarball entry `{clean_name}` is outside the tarball's top directory"
                    )));
                }
            }
        } else {
            clean_name
        };
        if strip_first && typeflag == b'1' {
            let link = linkname.strip_prefix("./").unwrap_or(&linkname);
            linkname = strip_first_component(link).unwrap_or_default().to_string();
        }
        if (clean_name.is_empty() || clean_name == ".") && typeflag == b'5' {
            discard_tar_padding(&mut decoder, size)?;
            continue;
        }

        tracker.count_entry(clean_name)?;
        let comps = validate_rel_components(clean_name, typeflag == b'5')?;
        let skip = match select {
            TarSelection::Archive(paths) if !paths.is_empty() => {
                let path = comps.join("/");
                if paths.contains(&path) {
                    if !matches!(typeflag, b'0' | b'\0') {
                        return Err(AgentPackageError::Provider(format!(
                            "omit_files entry `{path}` is not a regular file"
                        )));
                    }
                    omitted.insert(path);
                    true
                } else {
                    false
                }
            }
            TarSelection::FilesBelowTop(files) => !files.contains(&clean_name),
            _ => false,
        };
        if skip {
            // Left out, but still read to reach the next header, and still
            // counted against the expansion limits.
            let baseline = tracker.compressed_counter.load(Ordering::Relaxed);
            let mut buf = [0u8; 32 * 1024];
            let mut skipped = 0u64;
            while skipped < size {
                let want = (size - skipped).min(buf.len() as u64) as usize;
                decoder.read_exact(&mut buf[..want]).map_err(|e| {
                    AgentPackageError::Provider(format!(
                        "corrupt tar.gz stream while reading `{clean_name}`: {e}"
                    ))
                })?;
                skipped += want as u64;
                tracker.account_bytes(clean_name, skipped, baseline, None, want as u64)?;
            }
            discard_tar_padding(&mut decoder, size)?;
            continue;
        }

        match typeflag {
            b'5' => {
                let dir_path = join_no_symlink_dirs(target_root, &comps, false)?;
                std::fs::create_dir_all(&dir_path).map_err(|e| {
                    AgentPackageError::Provider(format!("{}: {e}", dir_path.display()))
                })?;
                let mode = (raw_mode & 0o777) | 0o700;
                deferred_dirs.push((dir_path, mode));
                discard_tar_padding(&mut decoder, size)?;
            }
            b'2' => {
                // Symlink: validate lexical resolution stays inside `canon_root`.
                validate_link_target(canon_root, target_root, &comps, &linkname)?;
                let link_path = join_no_symlink_dirs(target_root, &comps, true)?;
                if link_path.symlink_metadata().is_ok() {
                    let _ = std::fs::remove_file(&link_path);
                }
                std::os::unix::fs::symlink(&linkname, &link_path).map_err(|e| {
                    AgentPackageError::Provider(format!("{}: {e}", link_path.display()))
                })?;
                discard_tar_padding(&mut decoder, size)?;
            }
            b'1' => {
                // Hardlink: validate linkname points inside object, never escaping.
                let link_comps = validate_rel_components(
                    linkname.strip_prefix("./").unwrap_or(&linkname),
                    false,
                )?;
                let src_path = join_no_symlink_dirs(target_root, &link_comps, true)?;
                let canon_src = src_path.canonicalize().map_err(|e| {
                    AgentPackageError::Provider(format!(
                        "hardlink `{clean_name}` -> `{linkname}` target missing or invalid: {e}"
                    ))
                })?;
                if !canon_src.starts_with(canon_root) || !canon_src.is_file() {
                    return Err(AgentPackageError::Provider(format!(
                        "archive hardlink `{clean_name}` -> `{linkname}` escapes or is not a file"
                    )));
                }
                let dst_path = join_no_symlink_dirs(target_root, &comps, true)?;
                std::fs::hard_link(&canon_src, &dst_path).map_err(|e| {
                    AgentPackageError::Provider(format!("{}: {e}", dst_path.display()))
                })?;
                discard_tar_padding(&mut decoder, size)?;
            }
            b'0' | b'\0' => {
                let file_path = join_no_symlink_dirs(target_root, &comps, true)?;
                let mode = sanitize_file_mode(raw_mode);
                let mut out = OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .mode(mode)
                    .open(&file_path)
                    .map_err(|e| {
                        AgentPackageError::Provider(format!("{}: {e}", file_path.display()))
                    })?;

                let baseline = tracker.compressed_counter.load(Ordering::Relaxed);
                let mut remaining = size;
                let mut entry_written = 0u64;
                let mut buf = [0u8; 32 * 1024];
                while remaining > 0 {
                    let to_read = (remaining.min(buf.len() as u64)) as usize;
                    let n = decoder.read(&mut buf[..to_read]).map_err(|e| {
                        AgentPackageError::Provider(format!(
                            "corrupt tar.gz stream while extracting `{clean_name}`: {e}"
                        ))
                    })?;
                    if n == 0 {
                        return Err(AgentPackageError::Provider(format!(
                            "unexpected EOF in tar.gz while extracting `{clean_name}`"
                        )));
                    }
                    entry_written += n as u64;
                    tracker.account_bytes(clean_name, entry_written, baseline, None, n as u64)?;
                    out.write_all(&buf[..n]).map_err(|e| {
                        AgentPackageError::Provider(format!("{}: {e}", file_path.display()))
                    })?;
                    remaining -= n as u64;
                }
                out.flush().map_err(|e| {
                    AgentPackageError::Provider(format!("{}: {e}", file_path.display()))
                })?;
                std::fs::set_permissions(&file_path, std::fs::Permissions::from_mode(mode))
                    .map_err(|e| {
                        AgentPackageError::Provider(format!("{}: {e}", file_path.display()))
                    })?;
                discard_tar_padding(&mut decoder, size)?;
            }
            _ => unreachable!(),
        }
    }

    if let TarSelection::Archive(paths) = select
        && let Some(path) = paths.iter().find(|path| !omitted.contains(*path))
    {
        return Err(AgentPackageError::Provider(format!(
            "omit_files entry `{path}` is missing from the archive"
        )));
    }

    for (dir_path, mode) in deferred_dirs.into_iter().rev() {
        std::fs::set_permissions(&dir_path, std::fs::Permissions::from_mode(mode))
            .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", dir_path.display())))?;
    }
    Ok(())
}

fn read_tar_header_block<R: Read>(
    reader: &mut R,
    buf: &mut [u8; 512],
) -> Result<bool, AgentPackageError> {
    let mut read = 0usize;
    while read < 512 {
        let n = reader
            .read(&mut buf[read..])
            .map_err(|e| AgentPackageError::Provider(format!("reading tar.gz stream: {e}")))?;
        if n == 0 {
            if read == 0 {
                return Ok(false);
            }
            return Err(AgentPackageError::Provider(
                "truncated tar header block".to_string(),
            ));
        }
        read += n;
    }
    Ok(true)
}

fn verify_tar_checksum(header: &[u8; 512]) -> Result<(), AgentPackageError> {
    let expected = parse_tar_num(&header[148..156])?;
    let mut sum: u64 = 0;
    for (i, &b) in header.iter().enumerate() {
        sum += if (148..156).contains(&i) {
            b' ' as u64
        } else {
            b as u64
        };
    }
    if sum != expected {
        return Err(AgentPackageError::Provider(format!(
            "invalid tar header checksum (expected {expected}, got {sum})"
        )));
    }
    Ok(())
}

fn parse_tar_num(slice: &[u8]) -> Result<u64, AgentPackageError> {
    if !slice.is_empty() && (slice[0] & 0x80) != 0 {
        let mut acc: u64 = u64::from(slice[0] & 0x7f);
        for &b in &slice[1..] {
            acc = acc
                .checked_shl(8)
                .ok_or_else(|| AgentPackageError::Provider("tar base-256 overflow".to_string()))?
                | u64::from(b);
        }
        return Ok(acc);
    }
    let s = std::str::from_utf8(slice)
        .unwrap_or("")
        .trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
    if s.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(s, 8).map_err(|e| {
        AgentPackageError::Provider(format!("invalid octal number {s:?} in tar header: {e}"))
    })
}

fn parse_tar_cstr(slice: &[u8]) -> String {
    let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
    String::from_utf8_lossy(&slice[..end]).into_owned()
}

fn extract_tar_path_field(header: &[u8; 512]) -> Result<String, AgentPackageError> {
    let name = parse_tar_cstr(&header[0..100]);
    let prefix = if &header[257..263] == b"ustar\0" || &header[257..263] == b"ustar " {
        parse_tar_cstr(&header[345..500])
    } else {
        String::new()
    };
    if prefix.is_empty() {
        Ok(name)
    } else {
        Ok(format!("{prefix}/{name}"))
    }
}

fn read_tar_metadata_payload<R: Read>(
    reader: &mut R,
    size: u64,
    max_expanded: u64,
) -> Result<Vec<u8>, AgentPackageError> {
    if size > 1024 * 1024 || size > max_expanded {
        return Err(AgentPackageError::Provider(format!(
            "tar metadata header too large ({size} bytes)"
        )));
    }
    let mut data = vec![0u8; size as usize];
    reader
        .read_exact(&mut data)
        .map_err(|e| AgentPackageError::Provider(format!("reading tar metadata: {e}")))?;
    discard_tar_padding(reader, size)?;
    Ok(data)
}

fn discard_tar_padding<R: Read>(reader: &mut R, size: u64) -> Result<(), AgentPackageError> {
    let rem = (size % 512) as usize;
    if rem != 0 {
        let mut pad = [0u8; 512];
        reader
            .read_exact(&mut pad[..512 - rem])
            .map_err(|e| AgentPackageError::Provider(format!("reading tar padding: {e}")))?;
    }
    Ok(())
}

fn trim_trailing_nul(mut data: &[u8]) -> &[u8] {
    while let Some((&b'\0', rest)) = data.split_last() {
        data = rest;
    }
    data
}

fn parse_pax_records(data: &[u8]) -> Result<BTreeMap<String, String>, AgentPackageError> {
    let mut out = BTreeMap::new();
    let mut rest = data;
    while !rest.is_empty() {
        let Some(sp) = rest.iter().position(|&b| b == b' ') else {
            return Err(AgentPackageError::Provider(
                "malformed PAX record".to_string(),
            ));
        };
        let len_str = std::str::from_utf8(&rest[..sp])
            .map_err(|_| AgentPackageError::Provider("invalid PAX length".to_string()))?;
        let rec_len: usize = len_str
            .parse()
            .map_err(|_| AgentPackageError::Provider("invalid PAX length".to_string()))?;
        if rec_len <= sp + 1 || rec_len > rest.len() {
            return Err(AgentPackageError::Provider(
                "invalid PAX record length".to_string(),
            ));
        }
        let body = &rest[sp + 1..rec_len];
        let trimmed = body.strip_suffix(b"\n").unwrap_or(body);
        if let Some(eq) = trimmed.iter().position(|&b| b == b'=') {
            let key = String::from_utf8_lossy(&trimmed[..eq]).into_owned();
            let val = String::from_utf8_lossy(&trimmed[eq + 1..]).into_owned();
            out.insert(key, val);
        }
        rest = &rest[rec_len..];
    }
    Ok(out)
}

struct ZipCdEntry {
    name: String,
    flags: u16,
    method: u16,
    crc32: u32,
    compressed_size: u64,
    uncompressed_size: u64,
    ext_attrs: u32,
    local_header_offset: u64,
}

fn extract_zip(
    payload: &Path,
    canon_root: &Path,
    target_root: &Path,
    limits: ExtractLimits,
) -> Result<(), AgentPackageError> {
    let mut file = File::open(payload)
        .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", payload.display())))?;
    let file_len = file
        .metadata()
        .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", payload.display())))?
        .len();
    let entries = parse_zip_central_directory(&mut file, file_len, limits.max_entries)?;

    let counter = Arc::new(AtomicU64::new(0));
    let mut tracker = ExtractTracker::new(limits, Arc::clone(&counter));
    let mut deferred_dirs: Vec<(PathBuf, u32)> = Vec::new();

    for entry in entries {
        tracker.count_entry(&entry.name)?;
        if entry.flags & 0x0001 != 0 {
            return Err(AgentPackageError::Provider(format!(
                "zip entry `{}` is encrypted, which is unsupported",
                entry.name
            )));
        }
        let unix_mode = (entry.ext_attrs >> 16) & 0xffff;
        if unix_mode & 0o6000 != 0 {
            return Err(AgentPackageError::Provider(format!(
                "zip entry `{}` has setuid/setgid permissions",
                entry.name
            )));
        }
        let is_symlink = (unix_mode & 0o170000) == 0o120000;
        let is_dir = entry.name.ends_with('/') || (unix_mode & 0o170000) == 0o040000;
        if (unix_mode & 0o170000) != 0
            && !is_dir
            && !is_symlink
            && (unix_mode & 0o170000) != 0o100000
        {
            return Err(AgentPackageError::Provider(format!(
                "zip entry `{}` has unsupported special file mode 0o{unix_mode:o}",
                entry.name
            )));
        }

        let clean_name = entry.name.strip_prefix("./").unwrap_or(&entry.name);
        if (clean_name.is_empty() || clean_name == ".") && is_dir {
            continue;
        }
        let comps = validate_rel_components(clean_name, is_dir)?;

        if is_dir {
            let dir_path = join_no_symlink_dirs(target_root, &comps, false)?;
            std::fs::create_dir_all(&dir_path)
                .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", dir_path.display())))?;
            let mode = if unix_mode != 0 {
                (unix_mode & 0o777) | 0o700
            } else {
                0o755
            };
            deferred_dirs.push((dir_path, mode));
            continue;
        }

        let data_offset = locate_zip_local_data(&mut file, entry.local_header_offset, file_len)?;
        let baseline = counter.load(Ordering::Relaxed);
        file.seek(SeekFrom::Start(data_offset)).map_err(|e| {
            AgentPackageError::Provider(format!("seeking zip entry `{clean_name}`: {e}"))
        })?;
        let comp_take = (&mut file).take(entry.compressed_size);
        let comp_counted = SharedCounterReader {
            inner: comp_take,
            count: Arc::clone(&counter),
        };

        let mut reader: Box<dyn Read> = match entry.method {
            0 => Box::new(comp_counted),
            8 => Box::new(DeflateDecoder::new(comp_counted)),
            other => {
                return Err(AgentPackageError::Provider(format!(
                    "zip entry `{clean_name}` uses unsupported compression method {other}"
                )));
            }
        };

        if is_symlink {
            let mut target_bytes = Vec::new();
            let mut limited = reader.take(4097);
            limited.read_to_end(&mut target_bytes).map_err(|e| {
                AgentPackageError::Provider(format!("reading zip symlink `{clean_name}`: {e}"))
            })?;
            if target_bytes.len() > 4096 {
                return Err(AgentPackageError::Provider(format!(
                    "zip symlink `{clean_name}` target exceeds 4096 bytes"
                )));
            }
            let target = String::from_utf8(target_bytes).map_err(|_| {
                AgentPackageError::Provider(format!(
                    "zip symlink `{clean_name}` target is not UTF-8"
                ))
            })?;
            validate_link_target(canon_root, target_root, &comps, &target)?;
            let link_path = join_no_symlink_dirs(target_root, &comps, true)?;
            std::os::unix::fs::symlink(&target, &link_path).map_err(|e| {
                AgentPackageError::Provider(format!("{}: {e}", link_path.display()))
            })?;
            continue;
        }

        let file_path = join_no_symlink_dirs(target_root, &comps, true)?;
        let mode = if unix_mode != 0 {
            sanitize_file_mode(unix_mode)
        } else {
            0o755
        };
        let mut out = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(mode)
            .open(&file_path)
            .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", file_path.display())))?;

        let mut crc = crc32fast::Hasher::new();
        let mut entry_written = 0u64;
        let mut buf = [0u8; 32 * 1024];
        loop {
            let n = reader.read(&mut buf).map_err(|e| {
                AgentPackageError::Provider(format!("decompressing zip entry `{clean_name}`: {e}"))
            })?;
            if n == 0 {
                break;
            }
            entry_written += n as u64;
            tracker.account_bytes(
                clean_name,
                entry_written,
                baseline,
                Some(entry.compressed_size.max(1)),
                n as u64,
            )?;
            crc.update(&buf[..n]);
            out.write_all(&buf[..n]).map_err(|e| {
                AgentPackageError::Provider(format!("{}: {e}", file_path.display()))
            })?;
        }
        out.flush()
            .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", file_path.display())))?;
        if entry_written != entry.uncompressed_size {
            return Err(AgentPackageError::Provider(format!(
                "zip entry `{clean_name}` declared {} bytes, extracted {entry_written} bytes",
                entry.uncompressed_size
            )));
        }
        let actual_crc = crc.finalize();
        if actual_crc != entry.crc32 {
            return Err(AgentPackageError::Provider(format!(
                "zip entry `{clean_name}` CRC-32 mismatch (expected 0x{:08x}, got 0x{actual_crc:08x})",
                entry.crc32
            )));
        }
        std::fs::set_permissions(&file_path, std::fs::Permissions::from_mode(mode))
            .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", file_path.display())))?;
    }

    for (dir_path, mode) in deferred_dirs.into_iter().rev() {
        std::fs::set_permissions(&dir_path, std::fs::Permissions::from_mode(mode))
            .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", dir_path.display())))?;
    }
    Ok(())
}

fn parse_zip_central_directory(
    file: &mut File,
    file_len: u64,
    max_entries: usize,
) -> Result<Vec<ZipCdEntry>, AgentPackageError> {
    if file_len < 22 {
        return Err(AgentPackageError::Provider(
            "truncated zip archive".to_string(),
        ));
    }
    let search_len = file_len.min(65535 + 22) as usize;
    let search_start = file_len - search_len as u64;
    file.seek(SeekFrom::Start(search_start))
        .map_err(|e| AgentPackageError::Provider(format!("seeking zip EOCD: {e}")))?;
    let mut tail = vec![0u8; search_len];
    file.read_exact(&mut tail)
        .map_err(|e| AgentPackageError::Provider(format!("reading zip EOCD: {e}")))?;

    let eocd_pos = tail
        .windows(4)
        .rposition(|w| w == b"PK\x05\x06")
        .filter(|&pos| {
            pos + 22 <= tail.len() && u16_le(&tail, pos + 20) as usize == tail.len() - pos - 22
        })
        .ok_or_else(|| AgentPackageError::Provider("zip EOCD record not found".to_string()))?;

    let total_entries_16 = u16_le(&tail, eocd_pos + 10);
    let cd_size_32 = u32_le(&tail, eocd_pos + 12);
    let cd_offset_32 = u32_le(&tail, eocd_pos + 16);

    let (cd_offset, cd_size, total_entries) =
        if total_entries_16 == 0xffff || cd_size_32 == 0xffff_ffff || cd_offset_32 == 0xffff_ffff {
            // Look for Zip64 EOCD locator right before EOCD.
            if eocd_pos < 20 || &tail[eocd_pos - 20..eocd_pos - 16] != b"PK\x06\x07" {
                return Err(AgentPackageError::Provider(
                    "zip requires Zip64 EOCD locator".to_string(),
                ));
            }
            let z64_off = u64_le(&tail, eocd_pos - 12);
            let mut z64 = [0u8; 56];
            file.seek(SeekFrom::Start(z64_off))
                .map_err(|e| AgentPackageError::Provider(format!("seeking Zip64 EOCD: {e}")))?;
            file.read_exact(&mut z64)
                .map_err(|e| AgentPackageError::Provider(format!("reading Zip64 EOCD: {e}")))?;
            if &z64[0..4] != b"PK\x06\x06" {
                return Err(AgentPackageError::Provider(
                    "invalid Zip64 EOCD signature".to_string(),
                ));
            }
            (u64_le(&z64, 48), u64_le(&z64, 40), u64_le(&z64, 32))
        } else {
            (
                u64::from(cd_offset_32),
                u64::from(cd_size_32),
                u64::from(total_entries_16),
            )
        };

    if total_entries > max_entries as u64 {
        return Err(AgentPackageError::Provider(format!(
            "zip central directory declares {total_entries} entries, exceeding max_entries ({max_entries})"
        )));
    }
    if cd_offset.saturating_add(cd_size) > file_len || cd_size > 128 * 1024 * 1024 {
        return Err(AgentPackageError::Provider(
            "zip central directory bounds exceed archive".to_string(),
        ));
    }

    file.seek(SeekFrom::Start(cd_offset))
        .map_err(|e| AgentPackageError::Provider(format!("seeking zip central directory: {e}")))?;
    let mut cd = vec![0u8; cd_size as usize];
    file.read_exact(&mut cd)
        .map_err(|e| AgentPackageError::Provider(format!("reading zip central directory: {e}")))?;

    let mut pos = 0usize;
    let mut entries = Vec::with_capacity(total_entries as usize);
    while pos < cd.len() {
        if pos + 46 > cd.len() || &cd[pos..pos + 4] != b"PK\x01\x02" {
            return Err(AgentPackageError::Provider(
                "invalid zip central directory header".to_string(),
            ));
        }
        let flags = u16_le(&cd, pos + 8);
        let method = u16_le(&cd, pos + 10);
        let crc32 = u32_le(&cd, pos + 16);
        let mut comp_size = u64::from(u32_le(&cd, pos + 20));
        let mut uncomp_size = u64::from(u32_le(&cd, pos + 24));
        let name_len = u16_le(&cd, pos + 28) as usize;
        let extra_len = u16_le(&cd, pos + 30) as usize;
        let comment_len = u16_le(&cd, pos + 32) as usize;
        let ext_attrs = u32_le(&cd, pos + 38);
        let mut local_offset = u64::from(u32_le(&cd, pos + 42));

        let end = pos + 46 + name_len + extra_len + comment_len;
        if end > cd.len() {
            return Err(AgentPackageError::Provider(
                "truncated zip central directory entry".to_string(),
            ));
        }
        let name = String::from_utf8(cd[pos + 46..pos + 46 + name_len].to_vec()).map_err(|_| {
            AgentPackageError::Provider("zip entry path is not valid UTF-8".to_string())
        })?;
        let extra = &cd[pos + 46 + name_len..pos + 46 + name_len + extra_len];
        apply_zip64_extra(extra, &mut uncomp_size, &mut comp_size, &mut local_offset);

        entries.push(ZipCdEntry {
            name,
            flags,
            method,
            crc32,
            compressed_size: comp_size,
            uncompressed_size: uncomp_size,
            ext_attrs,
            local_header_offset: local_offset,
        });
        pos = end;
    }
    Ok(entries)
}

fn apply_zip64_extra(extra: &[u8], uncomp: &mut u64, comp: &mut u64, offset: &mut u64) {
    let mut i = 0usize;
    while i + 4 <= extra.len() {
        let id = u16_le(extra, i);
        let sz = u16_le(extra, i + 2) as usize;
        if i + 4 + sz > extra.len() {
            break;
        }
        if id == 0x0001 {
            let mut p = i + 4;
            let end = i + 4 + sz;
            if *uncomp == 0xffff_ffff && p + 8 <= end {
                *uncomp = u64_le(extra, p);
                p += 8;
            }
            if *comp == 0xffff_ffff && p + 8 <= end {
                *comp = u64_le(extra, p);
                p += 8;
            }
            if *offset == 0xffff_ffff && p + 8 <= end {
                *offset = u64_le(extra, p);
            }
        }
        i += 4 + sz;
    }
}

fn locate_zip_local_data(
    file: &mut File,
    local_offset: u64,
    file_len: u64,
) -> Result<u64, AgentPackageError> {
    if local_offset + 30 > file_len {
        return Err(AgentPackageError::Provider(
            "zip local header offset out of bounds".to_string(),
        ));
    }
    file.seek(SeekFrom::Start(local_offset))
        .map_err(|e| AgentPackageError::Provider(format!("seeking zip local header: {e}")))?;
    let mut lh = [0u8; 30];
    file.read_exact(&mut lh)
        .map_err(|e| AgentPackageError::Provider(format!("reading zip local header: {e}")))?;
    if &lh[0..4] != b"PK\x03\x04" {
        return Err(AgentPackageError::Provider(
            "invalid zip local file header signature".to_string(),
        ));
    }
    let name_len = u64::from(u16_le(&lh, 26));
    let extra_len = u64::from(u16_le(&lh, 28));
    Ok(local_offset + 30 + name_len + extra_len)
}

fn u16_le(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([b[i], b[i + 1]])
}

fn u32_le(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
}

fn u64_le(b: &[u8], i: usize) -> u64 {
    u64::from_le_bytes([
        b[i],
        b[i + 1],
        b[i + 2],
        b[i + 3],
        b[i + 4],
        b[i + 5],
        b[i + 6],
        b[i + 7],
    ])
}

fn validate_rel_components(
    raw: &str,
    allow_trailing_slash: bool,
) -> Result<Vec<String>, AgentPackageError> {
    let trimmed = if allow_trailing_slash {
        raw.trim_end_matches('/')
    } else {
        raw
    };
    if trimmed.is_empty()
        || trimmed.starts_with('/')
        || trimmed.contains('\0')
        || trimmed.contains('\\')
    {
        return Err(AgentPackageError::Provider(format!(
            "unsafe archive entry path {raw:?}"
        )));
    }
    let mut out = Vec::new();
    for comp in Path::new(trimmed).components() {
        match comp {
            Component::Normal(part) => {
                let s = part.to_str().ok_or_else(|| {
                    AgentPackageError::Provider(format!("non-UTF8 path component in {raw:?}"))
                })?;
                if s.is_empty() {
                    return Err(AgentPackageError::Provider(format!(
                        "empty component in {raw:?}"
                    )));
                }
                out.push(s.to_string());
            }
            _ => {
                return Err(AgentPackageError::Provider(format!(
                    "unsafe path traversal or prefix in archive entry {raw:?}"
                )));
            }
        }
    }
    if out.is_empty() {
        return Err(AgentPackageError::Provider(format!(
            "empty archive entry path {raw:?}"
        )));
    }
    Ok(out)
}

fn join_no_symlink_dirs(
    root: &Path,
    comps: &[String],
    create_parents_only: bool,
) -> Result<PathBuf, AgentPackageError> {
    let mut cur = root.to_path_buf();
    let dir_count = if create_parents_only {
        comps.len().saturating_sub(1)
    } else {
        comps.len()
    };
    for part in &comps[..dir_count] {
        cur.push(part);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err(AgentPackageError::Provider(format!(
                        "archive extraction refused non-directory or symlink intermediate component {}",
                        cur.display()
                    )));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir(&cur).map_err(|ce| {
                    AgentPackageError::Provider(format!("{}: {ce}", cur.display()))
                })?;
            }
            Err(e) => {
                return Err(AgentPackageError::Provider(format!(
                    "{}: {e}",
                    cur.display()
                )));
            }
        }
    }
    if create_parents_only && let Some(last) = comps.last() {
        cur.push(last);
        if let Ok(meta) = std::fs::symlink_metadata(&cur)
            && meta.file_type().is_dir()
        {
            return Err(AgentPackageError::Provider(format!(
                "archive file entry {} collides with an existing directory",
                cur.display()
            )));
        }
    }
    Ok(cur)
}

fn validate_link_target(
    canon_root: &Path,
    target_root: &Path,
    entry_comps: &[String],
    link_target: &str,
) -> Result<(), AgentPackageError> {
    if link_target.is_empty() || link_target.contains('\0') {
        return Err(AgentPackageError::Provider(format!(
            "invalid symlink target {link_target:?}"
        )));
    }
    let tp = Path::new(link_target);
    if tp.is_absolute() {
        return Err(AgentPackageError::Provider(format!(
            "archive symlink target {link_target:?} is absolute and escapes object"
        )));
    }
    // Start lexical stack from target_root relative to canon_root + entry parent.
    let rel_base = target_root
        .strip_prefix(canon_root)
        .unwrap_or(Path::new(""));
    let mut stack: Vec<String> = rel_base
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    if entry_comps.len() > 1 {
        stack.extend(entry_comps[..entry_comps.len() - 1].iter().cloned());
    }
    for comp in tp.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(s) => stack.push(s.to_string_lossy().into_owned()),
            Component::ParentDir => {
                if stack.pop().is_none() {
                    return Err(AgentPackageError::Provider(format!(
                        "archive symlink target {link_target:?} traverses outside object"
                    )));
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(AgentPackageError::Provider(format!(
                    "archive symlink target {link_target:?} escapes object"
                )));
            }
        }
    }
    Ok(())
}

fn sanitize_file_mode(raw: u32) -> u32 {
    if raw & 0o111 != 0 { 0o755 } else { 0o644 }
}

/// Post-extraction verification matching `provider::artifacts::check_tree`
/// (refuses escaping symlinks, dangling symlinks, setuid/setgid, special files,
/// and external hardlinks).
pub(crate) fn verify_extracted_tree(root: &Path) -> Result<(), AgentPackageError> {
    // A symlink's target is compared canonically, so the root is too: a
    // store under a symlinked directory (macOS `/var` -> `/private/var`)
    // would otherwise refuse every link inside it.
    let root = &root
        .canonicalize()
        .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", root.display())))?;
    let mut linked: BTreeMap<(u64, u64), (u64, u64, PathBuf)> = BTreeMap::new();
    walk_tree(root, root, &mut linked)?;
    if let Some((_, _, path)) = linked.values().find(|(seen, nlink, _)| seen < nlink) {
        return Err(AgentPackageError::Provider(format!(
            "{} is hard-linked outside its object",
            path.display()
        )));
    }
    let _ = BTreeSet::<String>::new();
    Ok(())
}

fn walk_tree(
    path: &Path,
    root: &Path,
    linked: &mut BTreeMap<(u64, u64), (u64, u64, PathBuf)>,
) -> Result<(), AgentPackageError> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(path)
        .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", path.display())))?;
    let kind = meta.file_type();
    if kind.is_symlink() {
        let resolved = path.canonicalize().map_err(|_| {
            AgentPackageError::Provider(format!(
                "symlink {} resolves to nothing (dangling)",
                path.display()
            ))
        })?;
        if !resolved.starts_with(root) {
            return Err(AgentPackageError::Provider(format!(
                "symlink {} resolves outside object to {}",
                path.display(),
                resolved.display()
            )));
        }
    } else if kind.is_dir() {
        for entry in std::fs::read_dir(path)
            .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", path.display())))?
        {
            let entry = entry
                .map_err(|e| AgentPackageError::Provider(format!("{}: {e}", path.display())))?;
            walk_tree(&entry.path(), root, linked)?;
        }
    } else if kind.is_file() {
        if meta.mode() & 0o6000 != 0 {
            return Err(AgentPackageError::Provider(format!(
                "{} is setuid or setgid",
                path.display()
            )));
        }
        if meta.nlink() > 1 {
            linked
                .entry((meta.dev(), meta.ino()))
                .or_insert((0, meta.nlink(), path.to_path_buf()))
                .0 += 1;
        }
    } else {
        return Err(AgentPackageError::Provider(format!(
            "{} is a device, FIFO or socket",
            path.display()
        )));
    }
    Ok(())
}
