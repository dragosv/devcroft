//! Minimal Mach-O code-signature reader and ad-hoc re-hasher, for the brew
//! applet's private `codesign` and its own verification
//! (`add-brew-package-layer` D4, D5). Ported from `spikes/zerobrew-signer`.
//! [`adhoc`] replaces a signature instead, for agent artifacts
//! (`add-agent-adhoc-resign` D4).
//!
//! The technique, rehashing an ad-hoc CodeDirectory in place, is the one
//! lld and Zig's linker use; no tool is taken (`docs/prior-art.md`).
//!
//! Scope: a slice that already carries an ad-hoc or linker-signed
//! signature gets its CodeDirectory code-slot hashes recomputed in place.
//! Unsigned slices and certificate-signed slices (non-empty CMS blob, or a
//! CodeDirectory without CS_ADHOC) are refused. Special slots are left alone:
//! zerobrew patches only load commands and data, never the requirements,
//! entitlements or Info.plist blobs the special slots hash.

pub mod adhoc;

use sha1::Sha1;
use sha2::{Digest, Sha256, Sha384};

const MH_MAGIC: u32 = 0xfeed_face;
const MH_MAGIC_64: u32 = 0xfeed_facf;
const FAT_MAGIC: u32 = 0xcafe_babe;
const FAT_MAGIC_64: u32 = 0xcafe_babf;
const LC_CODE_SIGNATURE: u32 = 0x1d;

/// The file types the kernel or dyld maps as code, and so checks a
/// signature for on arm64: an executable, a dylib, the dynamic linker and a
/// bundle. Everything else (an object file, a dSYM's companion, a core
/// file) is never signed, even by Apple's own tools, and never runs.
const SIGNED_FILETYPES: [u32; 4] = [0x2, 0x6, 0x7, 0x8];

const CSMAGIC_EMBEDDED_SIGNATURE: u32 = 0xfade_0cc0;
const CSMAGIC_CODEDIRECTORY: u32 = 0xfade_0c02;
const CSMAGIC_BLOBWRAPPER: u32 = 0xfade_0b01;
const CSSLOT_CODEDIRECTORY: u32 = 0;
const CSSLOT_ALTERNATE_CODEDIRECTORIES: u32 = 0x1000;
const CSSLOT_ALTERNATE_CODEDIRECTORY_LIMIT: u32 = 0x1005;
const CSSLOT_SIGNATURESLOT: u32 = 0x10000;

const CS_ADHOC: u32 = 0x2;
const CS_LINKER_SIGNED: u32 = 0x2_0000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Recompute stale hashes and write them back.
    Fix,
    /// Only report whether every hash matches.
    Check,
}

#[derive(Debug, Default, Clone)]
pub struct Report {
    pub slices: usize,
    pub code_directories: usize,
    pub stale_slots: usize,
    pub linker_signed: usize,
    /// Slices of a file type that's never signed: anything but an executable,
    /// a dylib, the dynamic linker or a bundle.
    pub unsigned_by_type: usize,
}

fn be32(d: &[u8], o: usize) -> Result<u32, String> {
    d.get(o..o + 4)
        .map(|b| u32::from_be_bytes(b.try_into().unwrap()))
        .ok_or_else(|| format!("truncated at {o:#x}"))
}
fn be64(d: &[u8], o: usize) -> Result<u64, String> {
    d.get(o..o + 8)
        .map(|b| u64::from_be_bytes(b.try_into().unwrap()))
        .ok_or_else(|| format!("truncated at {o:#x}"))
}
fn le32(d: &[u8], o: usize) -> Result<u32, String> {
    d.get(o..o + 4)
        .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
        .ok_or_else(|| format!("truncated at {o:#x}"))
}
fn le64(d: &[u8], o: usize) -> Result<u64, String> {
    d.get(o..o + 8)
        .map(|b| u64::from_le_bytes(b.try_into().unwrap()))
        .ok_or_else(|| format!("truncated at {o:#x}"))
}

/// The byte ranges of a file's slices: each architecture of a fat file, or
/// the whole of a thin one. Every range is inside `data`.
fn slices(data: &[u8]) -> Result<Vec<std::ops::Range<usize>>, String> {
    let magic_be = be32(data, 0)?;
    if magic_be != FAT_MAGIC && magic_be != FAT_MAGIC_64 {
        return Ok(std::iter::once(0..data.len()).collect());
    }
    let n = be32(data, 4)? as usize;
    let wide = magic_be == FAT_MAGIC_64;
    let mut out = Vec::with_capacity(n.min(16));
    for i in 0..n {
        let (off, size) = if wide {
            let e = 8 + i * 32;
            (be64(data, e + 8)?, be64(data, e + 16)?)
        } else {
            let e = 8 + i * 20;
            (
                u64::from(be32(data, e + 8)?),
                u64::from(be32(data, e + 12)?),
            )
        };
        let range = usize::try_from(off)
            .ok()
            .zip(usize::try_from(size).ok())
            .and_then(|(off, size)| Some(off..off.checked_add(size)?))
            .filter(|r| r.end <= data.len())
            .ok_or_else(|| format!("fat slice {i} out of bounds"))?;
        out.push(range);
    }
    Ok(out)
}

/// True if the first bytes look like a thin or fat Mach-O.
pub fn is_macho(head: &[u8]) -> bool {
    if head.len() < 8 {
        return false;
    }
    let le = u32::from_le_bytes(head[0..4].try_into().unwrap());
    let be = u32::from_be_bytes(head[0..4].try_into().unwrap());
    if le == MH_MAGIC || le == MH_MAGIC_64 {
        return true;
    }
    // FAT_MAGIC collides with Java class files (0xcafebabe); those carry a
    // version >= 45 where a fat header carries a small arch count.
    (be == FAT_MAGIC || be == FAT_MAGIC_64)
        && u32::from_be_bytes(head[4..8].try_into().unwrap()) < 20
}

/// Process a whole file (thin or fat) in memory.
///
/// # Errors
///
/// A message naming why the file is refused: unsigned, certificate-signed,
/// a layout that no longer matches its signature, or a truncated file.
pub fn process(data: &mut [u8], mode: Mode) -> Result<Report, String> {
    let mut report = Report::default();
    let ranges = slices(data)?;
    let fat = ranges.len() != 1 || ranges[0] != (0..data.len());
    for (i, range) in ranges.into_iter().enumerate() {
        let slice = &mut data[range];
        if fat {
            process_thin(slice, mode, &mut report).map_err(|e| format!("slice {i}: {e}"))?;
        } else {
            process_thin(slice, mode, &mut report)?;
        }
    }
    Ok(report)
}

fn process_thin(data: &mut [u8], mode: Mode, report: &mut Report) -> Result<(), String> {
    report.slices += 1;
    let magic = le32(data, 0)?;
    let header = match magic {
        MH_MAGIC_64 => 32,
        MH_MAGIC => 28,
        other => return Err(format!("not a little-endian Mach-O slice ({other:#x})")),
    };
    // An object file in a bottle (`.o`, Go's `.syso`) carries no
    // signature and needs none: neither checked nor re-signed (task 6.2).
    if !SIGNED_FILETYPES.contains(&le32(data, 12)?) {
        report.unsigned_by_type += 1;
        return Ok(());
    }
    let ncmds = le32(data, 16)? as usize;
    let mut at = header;
    let mut sig: Option<(usize, usize)> = None;
    for _ in 0..ncmds {
        let cmd = le32(data, at)?;
        let size = le32(data, at + 4)? as usize;
        if size < 8 {
            return Err("bad load command size".into());
        }
        if cmd == LC_CODE_SIGNATURE {
            sig = Some((le32(data, at + 8)? as usize, le32(data, at + 12)? as usize));
        }
        at += size;
    }
    let (sig_off, sig_size) = sig.ok_or("unsigned: no LC_CODE_SIGNATURE (refused in 1.0)")?;
    if sig_off + sig_size > data.len() {
        return Err("signature extends past the slice".into());
    }
    if be32(data, sig_off)? != CSMAGIC_EMBEDDED_SIGNATURE {
        return Err("LC_CODE_SIGNATURE does not point at an embedded signature".into());
    }
    let count = be32(data, sig_off + 8)? as usize;
    let mut cds = Vec::new();
    for i in 0..count {
        let ty = be32(data, sig_off + 12 + i * 8)?;
        let off = be32(data, sig_off + 16 + i * 8)? as usize;
        let blob = sig_off + off;
        match ty {
            CSSLOT_CODEDIRECTORY
            | CSSLOT_ALTERNATE_CODEDIRECTORIES..CSSLOT_ALTERNATE_CODEDIRECTORY_LIMIT => {
                if be32(data, blob)? != CSMAGIC_CODEDIRECTORY {
                    return Err(format!("slot {ty:#x} is not a CodeDirectory"));
                }
                cds.push(blob);
            }
            CSSLOT_SIGNATURESLOT => {
                if be32(data, blob)? != CSMAGIC_BLOBWRAPPER {
                    return Err("bad CMS wrapper".into());
                }
                // An ad-hoc signature may carry an empty wrapper (8 bytes).
                if be32(data, blob + 4)? > 8 {
                    return Err("certificate-signed (CMS present): refused".into());
                }
            }
            _ => {}
        }
    }
    if cds.is_empty() {
        return Err("signature has no CodeDirectory".into());
    }
    for cd in cds {
        report.code_directories += 1;
        rehash(data, cd, sig_off, mode, report)?;
    }
    Ok(())
}

fn rehash(
    data: &mut [u8],
    cd: usize,
    sig_off: usize,
    mode: Mode,
    report: &mut Report,
) -> Result<(), String> {
    let version = be32(data, cd + 8)?;
    let flags = be32(data, cd + 12)?;
    if flags & CS_ADHOC == 0 {
        return Err("CodeDirectory without CS_ADHOC: certificate-signed, refused".into());
    }
    if flags & CS_LINKER_SIGNED != 0 {
        report.linker_signed += 1;
    }
    let hash_offset = be32(data, cd + 16)? as usize;
    let n_code = be32(data, cd + 28)? as usize;
    let mut code_limit = be32(data, cd + 32)? as u64;
    let hash_size = data[cd + 36] as usize;
    let hash_type = data[cd + 37];
    let page_shift = data[cd + 39];
    if version >= 0x20300 {
        let cl64 = be64(data, cd + 56)?;
        if cl64 != 0 {
            code_limit = cl64;
        }
    }
    let code_limit = code_limit as usize;
    if code_limit != sig_off {
        return Err(format!(
            "codeLimit {code_limit:#x} != signature offset {sig_off:#x}; file layout changed"
        ));
    }
    let page = if page_shift == 0 {
        code_limit
    } else {
        1usize << page_shift
    };
    let expected = code_limit.div_ceil(page);
    if n_code != expected {
        return Err(format!("nCodeSlots {n_code} != {expected}"));
    }
    for slot in 0..n_code {
        let start = slot * page;
        let end = (start + page).min(code_limit);
        let digest = hash(hash_type, &data[start..end])?;
        if digest.len() < hash_size {
            return Err("hash size larger than digest".into());
        }
        let at = cd + hash_offset + slot * hash_size;
        let stored = data
            .get(at..at + hash_size)
            .ok_or("hash slot out of bounds")?;
        if stored != &digest[..hash_size] {
            report.stale_slots += 1;
            if mode == Mode::Fix {
                data[at..at + hash_size].copy_from_slice(&digest[..hash_size]);
            }
        }
    }
    Ok(())
}

fn hash(ty: u8, bytes: &[u8]) -> Result<Vec<u8>, String> {
    Ok(match ty {
        1 => Sha1::digest(bytes).to_vec(),
        2 | 3 => Sha256::digest(bytes).to_vec(), // 3 = SHA-256 truncated to 20
        4 => Sha384::digest(bytes).to_vec(),
        other => return Err(format!("unsupported hash type {other}")),
    })
}

/// Re-hash `path`. A file with one name is written through a temporary
/// copy and a rename: a crash never leaves a half-written binary, and the
/// kernel's per-vnode signature cache sees a new file. Overwriting a Mach-O
/// that has already run gets it killed (measured in the zerobrew spike).
///
/// A file with several names (a bottle's hard links: `perl` and
/// `perl5.44.0`) is rewritten in place instead, so every name gets the new
/// hashes. A copy and a rename would give one name a new file and leave the
/// others on the old one, still patched and no longer matching its
/// signature; zerobrew then saw nothing left to patch under the other name
/// and never signed it (task 6.2, `perl`). In place is safe here because the
/// signer only runs during an install, on files extracted for it that have
/// never run. The length never changes. Nothing is written when no hash was
/// stale.
///
/// # Errors
///
/// The refusal from [`process`], or an I/O error, as a message.
pub fn resign(path: &std::path::Path) -> Result<Report, String> {
    let mut data = std::fs::read(path).map_err(|e| e.to_string())?;
    let report = process(&mut data, Mode::Fix)?;
    if report.stale_slots == 0 {
        return Ok(report);
    }
    write_back(path, &data)?;
    Ok(report)
}

/// Write `data`, the same length as the file, back to `path`, as
/// [`resign`] describes: through a copy and a rename for a file with one
/// name, in place for one with several.
fn write_back(path: &std::path::Path, data: &[u8]) -> Result<(), String> {
    use std::os::unix::fs::{FileExt, MetadataExt, PermissionsExt};
    let meta = std::fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    let perms = meta.permissions();
    if meta.nlink() > 1 {
        let writable = std::fs::Permissions::from_mode(perms.mode() | 0o200);
        let written = std::fs::set_permissions(path, writable)
            .and_then(|()| std::fs::OpenOptions::new().write(true).open(path))
            .and_then(|f| f.write_all_at(data, 0).and_then(|()| f.sync_data()));
        let restored = std::fs::set_permissions(path, perms);
        return written.and(restored).map_err(|e| e.to_string());
    }
    // A fresh name, created exclusively: an existing file of that name (a
    // member of the same archive) is never truncated, and only the file this
    // call created is ever removed.
    let (tmp, mut file) = {
        let mut attempt = 0;
        loop {
            let mut name = path.as_os_str().to_owned();
            name.push(format!(
                ".devcroft-sign.{}.{:016x}",
                std::process::id(),
                rand::random::<u64>()
            ));
            let tmp = std::path::PathBuf::from(name);
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)
            {
                Ok(f) => break (tmp, f),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && attempt < 8 => {
                    attempt += 1;
                }
                Err(e) => return Err(e.to_string()),
            }
        }
    };
    let written = std::io::Write::write_all(&mut file, data)
        .and_then(|()| file.sync_data())
        .and_then(|()| std::fs::set_permissions(&tmp, perms))
        .and_then(|()| std::fs::rename(&tmp, path));
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    Ok(())
}

/// Check `path` without changing it: `Ok(None)` if it isn't a Mach-O,
/// `Ok(Some(()))` if every CodeDirectory's code slots match, and an error
/// naming the problem otherwise.
///
/// # Errors
///
/// A message: stale hashes, or any refusal from [`process`].
pub fn verify_file(path: &std::path::Path) -> Result<Option<()>, String> {
    let mut data = std::fs::read(path).map_err(|e| e.to_string())?;
    if !is_macho(&data) {
        return Ok(None);
    }
    let report = process(&mut data, Mode::Check)?;
    if report.stale_slots > 0 {
        return Err(format!(
            "{} code page hash(es) do not match the file",
            report.stale_slots
        ));
    }
    Ok(Some(()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE_SHIFT: u8 = 12;

    /// A thin arm64 Mach-O whose code region is `code`, signed with one
    /// CodeDirectory per `hash_types` entry (the first in slot 0, the rest
    /// alternates), with `flags`, and an optional CMS wrapper of `cms` bytes.
    pub(super) fn synth(
        code_len: usize,
        flags: u32,
        hash_types: &[u8],
        cms: Option<usize>,
    ) -> Vec<u8> {
        // mach_header_64, LC_CODE_SIGNATURE at 32, then a `__TEXT`
        // LC_SEGMENT_64 at 48 covering the code.
        let header = 32 + 16 + 72;
        let code_limit = header.max(code_len).next_multiple_of(16);
        let mut out = vec![0u8; code_limit];
        out[0..4].copy_from_slice(&MH_MAGIC_64.to_le_bytes());
        out[4..8].copy_from_slice(&0x0100_000cu32.to_le_bytes()); // arm64
        out[12..16].copy_from_slice(&2u32.to_le_bytes()); // MH_EXECUTE
        out[16..20].copy_from_slice(&2u32.to_le_bytes()); // ncmds
        out[20..24].copy_from_slice(&88u32.to_le_bytes()); // sizeofcmds
        for (i, b) in out.iter_mut().enumerate().skip(header) {
            *b = (i % 251) as u8;
        }
        let page = 1usize << PAGE_SHIFT;
        let n_code = code_limit.div_ceil(page);
        // The superblob's size is part of page 0 (LC_CODE_SIGNATURE's
        // datasize), so it's computed and written before any hash.
        let size_of = |ty: u8| match ty {
            1 => 20,
            2 => 32,
            4 => 48,
            _ => unreachable!(),
        };
        let blob_count = hash_types.len() + usize::from(cms.is_some());
        let total: usize = 12
            + 8 * blob_count
            + hash_types
                .iter()
                .map(|&t| 88 + 2 + n_code * size_of(t))
                .sum::<usize>()
            + cms.map_or(0, |n| 8 + n);
        out[48..52].copy_from_slice(&0x19u32.to_le_bytes()); // LC_SEGMENT_64
        out[52..56].copy_from_slice(&72u32.to_le_bytes());
        out[56..62].copy_from_slice(b"__TEXT");
        out[96..104].copy_from_slice(&(code_limit as u64).to_le_bytes()); // filesize
        out[32..36].copy_from_slice(&LC_CODE_SIGNATURE.to_le_bytes());
        out[36..40].copy_from_slice(&16u32.to_le_bytes());
        out[40..44].copy_from_slice(&(code_limit as u32).to_le_bytes());
        out[44..48].copy_from_slice(&(total as u32).to_le_bytes());
        let mut cds = Vec::new();
        for &ty in hash_types {
            let size = size_of(ty);
            let hdr = 88usize;
            let ident = b"t\0";
            let hash_offset = hdr + ident.len();
            let mut cd = vec![0u8; hash_offset + n_code * size];
            let put = |cd: &mut Vec<u8>, at: usize, v: u32| {
                cd[at..at + 4].copy_from_slice(&v.to_be_bytes())
            };
            let len = cd.len() as u32;
            put(&mut cd, 0, CSMAGIC_CODEDIRECTORY);
            put(&mut cd, 4, len);
            put(&mut cd, 8, 0x20400);
            put(&mut cd, 12, flags);
            put(&mut cd, 16, hash_offset as u32);
            put(&mut cd, 20, hdr as u32);
            put(&mut cd, 24, 0);
            put(&mut cd, 28, n_code as u32);
            put(&mut cd, 32, code_limit as u32);
            cd[36] = size as u8;
            cd[37] = ty;
            cd[39] = PAGE_SHIFT;
            cd[hdr..hdr + ident.len()].copy_from_slice(ident);
            for slot in 0..n_code {
                let end = ((slot + 1) * page).min(code_limit);
                let d = hash(ty, &out[slot * page..end]).unwrap();
                let at = hash_offset + slot * size;
                cd[at..at + size].copy_from_slice(&d[..size]);
            }
            cds.push(cd);
        }
        let mut blobs: Vec<(u32, Vec<u8>)> = cds
            .into_iter()
            .enumerate()
            .map(|(i, cd)| {
                let slot = if i == 0 {
                    CSSLOT_CODEDIRECTORY
                } else {
                    CSSLOT_ALTERNATE_CODEDIRECTORIES + i as u32 - 1
                };
                (slot, cd)
            })
            .collect();
        if let Some(n) = cms {
            let mut w = vec![0u8; 8 + n];
            w[0..4].copy_from_slice(&CSMAGIC_BLOBWRAPPER.to_be_bytes());
            w[4..8].copy_from_slice(&((8 + n) as u32).to_be_bytes());
            blobs.push((CSSLOT_SIGNATURESLOT, w));
        }
        let index_len = 12 + 8 * blobs.len();
        let mut sb = vec![0u8; index_len];
        sb[0..4].copy_from_slice(&CSMAGIC_EMBEDDED_SIGNATURE.to_be_bytes());
        sb[8..12].copy_from_slice(&(blobs.len() as u32).to_be_bytes());
        for (i, (slot, blob)) in blobs.iter().enumerate() {
            let off = sb.len() as u32;
            sb[12 + i * 8..16 + i * 8].copy_from_slice(&slot.to_be_bytes());
            sb[16 + i * 8..20 + i * 8].copy_from_slice(&off.to_be_bytes());
            sb.extend_from_slice(blob);
        }
        assert_eq!(sb.len(), total);
        sb[4..8].copy_from_slice(&(total as u32).to_be_bytes());
        out.extend_from_slice(&sb);
        out
    }

    pub(super) fn fat(slices: &[Vec<u8>]) -> Vec<u8> {
        let align = 1usize << 14;
        let mut out = vec![0u8; align];
        out[0..4].copy_from_slice(&FAT_MAGIC.to_be_bytes());
        out[4..8].copy_from_slice(&(slices.len() as u32).to_be_bytes());
        for (i, s) in slices.iter().enumerate() {
            let off = out.len();
            let e = 8 + i * 20;
            out[e + 8..e + 12].copy_from_slice(&(off as u32).to_be_bytes());
            out[e + 12..e + 16].copy_from_slice(&(s.len() as u32).to_be_bytes());
            out[e + 16..e + 20].copy_from_slice(&14u32.to_be_bytes());
            out.extend_from_slice(s);
            out.resize(out.len().next_multiple_of(align), 0);
        }
        out
    }

    fn patch_code(data: &mut [u8], at: usize) {
        data[at] ^= 0xff;
    }

    #[test]
    fn linker_signed_is_rehashed() {
        let mut d = synth(3 * 4096 + 100, CS_ADHOC | CS_LINKER_SIGNED, &[2], None);
        assert_eq!(process(&mut d.clone(), Mode::Check).unwrap().stale_slots, 0);
        patch_code(&mut d, 5000);
        let r = process(&mut d, Mode::Fix).unwrap();
        assert_eq!((r.stale_slots, r.linker_signed), (1, 1));
        assert_eq!(process(&mut d, Mode::Check).unwrap().stale_slots, 0);
    }

    #[test]
    fn adhoc_with_alternate_code_directories_rehashes_each() {
        let mut d = synth(2 * 4096, CS_ADHOC, &[1, 2, 4], Some(0));
        patch_code(&mut d, 100);
        let r = process(&mut d, Mode::Fix).unwrap();
        assert_eq!((r.code_directories, r.stale_slots), (3, 3));
        assert_eq!(process(&mut d, Mode::Check).unwrap().stale_slots, 0);
    }

    #[test]
    fn fat_is_handled_per_slice() {
        let a = synth(4096, CS_ADHOC, &[2], None);
        let b = synth(2 * 4096, CS_ADHOC, &[2], None);
        let mut d = fat(&[a, b]);
        assert!(is_macho(&d));
        patch_code(&mut d, (1 << 14) + 200); // inside the first slice
        let r = process(&mut d, Mode::Fix).unwrap();
        assert_eq!((r.slices, r.stale_slots), (2, 1));
        assert_eq!(process(&mut d, Mode::Check).unwrap().stale_slots, 0);
    }

    #[test]
    fn an_unsigned_object_file_is_left_alone_and_an_unsigned_dylib_is_not() {
        let mut d = synth(4096, CS_ADHOC, &[2], None);
        d[16..20].copy_from_slice(&0u32.to_le_bytes()); // no load commands
        d[12..16].copy_from_slice(&1u32.to_le_bytes()); // MH_OBJECT
        let before = d.clone();
        for mode in [Mode::Fix, Mode::Check] {
            let r = process(&mut d, mode).unwrap();
            assert_eq!((r.unsigned_by_type, r.stale_slots), (1, 0));
        }
        assert_eq!(d, before, "an object file is never rewritten");
        d[12..16].copy_from_slice(&6u32.to_le_bytes()); // MH_DYLIB
        assert!(
            process(&mut d, Mode::Check)
                .unwrap_err()
                .contains("unsigned")
        );
    }

    #[test]
    fn unsigned_is_refused() {
        let mut d = synth(4096, CS_ADHOC, &[2], None);
        d[16..20].copy_from_slice(&0u32.to_le_bytes()); // no load commands
        let e = process(&mut d, Mode::Fix).unwrap_err();
        assert!(e.contains("unsigned"), "{e}");
    }

    #[test]
    fn certificate_signed_is_refused() {
        let mut cms = synth(4096, CS_ADHOC, &[2], Some(64));
        let e = process(&mut cms, Mode::Fix).unwrap_err();
        assert!(e.contains("certificate-signed"), "{e}");
        let mut no_adhoc = synth(4096, 0, &[2], None);
        let e = process(&mut no_adhoc, Mode::Fix).unwrap_err();
        assert!(e.contains("certificate-signed"), "{e}");
    }

    #[test]
    fn moved_code_limit_is_refused() {
        let mut d = synth(4096, CS_ADHOC, &[2], None);
        // Point LC_CODE_SIGNATURE 16 bytes further: the layout no longer
        // matches the CodeDirectory's codeLimit.
        let off = u32::from_le_bytes(d[40..44].try_into().unwrap()) + 16;
        d.splice(off as usize - 16..off as usize - 16, [0u8; 16]);
        d[40..44].copy_from_slice(&off.to_le_bytes());
        let e = process(&mut d, Mode::Fix).unwrap_err();
        assert!(e.contains("codeLimit"), "{e}");
    }

    #[test]
    fn resign_and_verify_through_files() {
        let dir = std::env::temp_dir().join(format!("dc-macho-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bin");
        let mut d = synth(4096 * 2, CS_ADHOC, &[2], None);
        patch_code(&mut d, 4500);
        std::fs::write(&path, &d).unwrap();
        assert!(verify_file(&path).unwrap_err().contains("do not match"));
        resign(&path).unwrap();
        assert_eq!(verify_file(&path).unwrap(), Some(()));
        assert!(!dir.join("bin.devcroft-sign").exists());
        std::fs::write(dir.join("text"), b"#!/bin/sh\n").unwrap();
        assert_eq!(verify_file(&dir.join("text")).unwrap(), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn resign_keeps_hard_links_on_one_file() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = std::env::temp_dir().join(format!("dc-macho-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (a, b) = (dir.join("perl"), dir.join("perl5.44.0"));
        let mut d = synth(4096 * 2, CS_ADHOC, &[2], None);
        patch_code(&mut d, 4500);
        std::fs::write(&a, &d).unwrap();
        std::fs::set_permissions(&a, std::fs::Permissions::from_mode(0o555)).unwrap();
        std::fs::hard_link(&a, &b).unwrap();
        resign(&a).unwrap();
        for p in [&a, &b] {
            assert_eq!(verify_file(p).unwrap(), Some(()), "{}", p.display());
        }
        let (ma, mb) = (
            std::fs::metadata(&a).unwrap(),
            std::fs::metadata(&b).unwrap(),
        );
        assert_eq!(ma.ino(), mb.ino(), "still one file");
        assert_eq!(ma.permissions().mode() & 0o777, 0o555, "mode restored");
        // Nothing stale: nothing written, so a single name keeps its inode.
        let c = dir.join("single");
        std::fs::copy(&a, &c).unwrap();
        let ino = std::fs::metadata(&c).unwrap().ino();
        resign(&c).unwrap();
        assert_eq!(std::fs::metadata(&c).unwrap().ino(), ino);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        for p in [&a, &b, &c] {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A real linker-signed binary from this toolchain: patched, re-signed,
    /// and accepted by the parser. Never executed after patching.
    #[cfg(target_os = "macos")]
    #[test]
    fn real_test_binary_round_trips() {
        let mut d = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        assert!(is_macho(&d));
        assert_eq!(process(&mut d.clone(), Mode::Check).unwrap().stale_slots, 0);
        let at = d.len() / 3;
        patch_code(&mut d, at);
        assert!(process(&mut d, Mode::Fix).unwrap().stale_slots >= 1);
        assert_eq!(process(&mut d, Mode::Check).unwrap().stale_slots, 0);
    }
}
