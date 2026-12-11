//! Minimal Mach-O code-signature reader and ad-hoc re-hasher.
//!
//! Scope (spike): a slice that already carries an ad-hoc or linker-signed
//! signature gets its CodeDirectory code-slot hashes recomputed in place.
//! Unsigned slices and certificate-signed slices (non-empty CMS blob, or a
//! CodeDirectory without CS_ADHOC) are refused. Special slots are left alone:
//! zerobrew patches only load commands and data, never the requirements,
//! entitlements or Info.plist blobs the special slots hash.

use sha1::Sha1;
use sha2::{Digest, Sha256, Sha384};

const MH_MAGIC: u32 = 0xfeed_face;
const MH_MAGIC_64: u32 = 0xfeed_facf;
const FAT_MAGIC: u32 = 0xcafe_babe;
const FAT_MAGIC_64: u32 = 0xcafe_babf;
const LC_CODE_SIGNATURE: u32 = 0x1d;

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
pub fn process(data: &mut [u8], mode: Mode) -> Result<Report, String> {
    let mut report = Report::default();
    let magic_be = be32(data, 0)?;
    if magic_be == FAT_MAGIC || magic_be == FAT_MAGIC_64 {
        let n = be32(data, 4)? as usize;
        let wide = magic_be == FAT_MAGIC_64;
        for i in 0..n {
            let (off, size) = if wide {
                let e = 8 + i * 32;
                (be64(data, e + 8)? as usize, be64(data, e + 16)? as usize)
            } else {
                let e = 8 + i * 20;
                (be32(data, e + 8)? as usize, be32(data, e + 12)? as usize)
            };
            let slice = data
                .get_mut(off..off + size)
                .ok_or_else(|| format!("fat slice {i} out of bounds"))?;
            process_thin(slice, mode, &mut report).map_err(|e| format!("slice {i}: {e}"))?;
        }
    } else {
        process_thin(data, mode, &mut report)?;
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
