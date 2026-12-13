//! Replace a Mach-O's code signature with an ad-hoc one, without the hardened
//! runtime (`add-agent-adhoc-resign` D4).
//!
//! dyld ignores `DYLD_*` variables in a binary signed with the hardened
//! runtime unless it carries `allow-dyld-environment-variables`, and removes
//! them from its environment, so nothing it starts has them either (measured
//! with Claude Code 2.1.332, `docs/known-gaps.md`). For an agent artifact
//! whose recipe declares `macos_signature = "adhoc"`, the vendor's signature
//! is replaced, after its published digest has been verified, so devcroft's
//! redirect library reaches the agent and what it starts.
//!
//! A slice that is already ad-hoc without the hardened runtime and carries
//! no CMS blob (what `ld64` and `lld` write for a dylib or a native addon) is
//! left as it is: dyld already honours `DYLD_*` for it, it has no team to
//! drop, and a linker signature's region is sized for one CodeDirectory, so
//! the signature below wouldn't fit in it.
//!
//! What is written, for every other slice that can run (an executable, a
//! dylib, the dynamic linker or a bundle):
//!
//! - an embedded-signature SuperBlob with exactly two blobs: one SHA-256
//!   CodeDirectory (version `0x20400`, flags `CS_ADHOC` only, so no
//!   `CS_RUNTIME`, no team) and an empty requirements set. No entitlements, no
//!   CMS blob, no alternate CodeDirectories.
//! - the old signature's identifier and page size. The page size is kept so
//!   the new directory has the same number of code slots as the old one and
//!   fits where it was: Claude Code is signed with 16 KiB pages, and 4 KiB
//!   pages would quadruple the directory.
//! - the executable segment taken from `__TEXT`, flagged as the main binary
//!   for an executable; none of the entitlement-derived flags, since the
//!   entitlements are dropped.
//! - the old Info.plist slot hash, when the old SHA-256 directory had one: it
//!   hashes a section this step doesn't change.
//!
//! The old signature must end the slice, as `codesign` and the linkers
//! place it, and an executable must have a `__TEXT` segment; anything else is
//! refused. The new signature goes inside the old one's `LC_CODE_SIGNATURE`
//! region, padded with zeros; the load commands are untouched, so `datasize` keeps
//! the region's size, as `codesign` does when it reserves room. A file whose
//! new signature wouldn't fit is refused, never grown. The output is a pure
//! function of the input bytes.
//!
//! The format follows Apple's published `cs_blobs.h`; no tool is taken
//! (`docs/prior-art.md`).

use sha2::{Digest, Sha256};

use super::{
    CS_ADHOC, CSMAGIC_CODEDIRECTORY, CSMAGIC_EMBEDDED_SIGNATURE, CSSLOT_ALTERNATE_CODEDIRECTORIES,
    CSSLOT_ALTERNATE_CODEDIRECTORY_LIMIT, CSSLOT_CODEDIRECTORY, CSSLOT_SIGNATURESLOT,
    LC_CODE_SIGNATURE, MH_MAGIC, MH_MAGIC_64, SIGNED_FILETYPES, be32, is_macho, le32, le64, slices,
    write_back,
};

const LC_SEGMENT_64: u32 = 0x19;
const MH_EXECUTE: u32 = 0x2;
const MACH_HEADER_64: usize = 32;
const SEGMENT_COMMAND_64: usize = 72;
const TEXT_SEGMENT: [u8; 16] = *b"__TEXT\0\0\0\0\0\0\0\0\0\0";

const CSMAGIC_REQUIREMENTS: u32 = 0xfade_0c01;
const CSSLOT_REQUIREMENTS: u32 = 2;
const CS_HASHTYPE_SHA256: u8 = 2;
const CS_EXECSEG_MAIN_BINARY: u64 = 0x1;
const CS_RUNTIME: u32 = 0x1_0000;
const CD_VERSION: u32 = 0x2_0400;
/// The CodeDirectory header up to and including `execSegFlags` (version
/// `0x20400`).
const CD_HEADER: usize = 88;
const HASH_SIZE: usize = 32;
/// Slot 1, the Info.plist, and slot 2, the requirements.
const SPECIAL_SLOTS: usize = 2;
/// An empty requirements set: magic, length 12, count 0.
const EMPTY_REQUIREMENTS: [u8; 12] = {
    let m = CSMAGIC_REQUIREMENTS.to_be_bytes();
    [m[0], m[1], m[2], m[3], 0, 0, 0, 12, 0, 0, 0, 0]
};
/// More index entries than any signature `codesign` writes; a larger count is
/// a malformed file, not a signature.
const MAX_BLOBS: usize = 64;

/// What [`sign`] did to a file.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Signed {
    /// Slices whose signature was replaced.
    pub slices: usize,
    /// Slices of a file type that is never signed (an object file), left
    /// as they were.
    pub skipped: usize,
    /// Slices already ad-hoc without the hardened runtime, left as they
    /// were.
    pub kept: usize,
    /// The identifier carried over, from the first slice re-signed.
    pub identifier: String,
}

/// Replace the signature of every slice of a thin or fat Mach-O in `data`.
///
/// # Errors
///
/// A message naming why the file is refused: not a 64-bit Mach-O, no
/// signature region to write into, a malformed signature, a page size this
/// signer doesn't write, or a new signature that wouldn't fit. `data` may be
/// partly rewritten on error; the caller discards it.
pub fn sign(data: &mut [u8]) -> Result<Signed, String> {
    let mut out = Signed::default();
    let ranges = slices(data)?;
    let fat = ranges.len() != 1 || ranges[0] != (0..data.len());
    for (i, range) in ranges.into_iter().enumerate() {
        let slice = &mut data[range];
        let signed = sign_thin(slice, &mut out);
        if fat {
            signed.map_err(|e| format!("slice {i}: {e}"))?;
        } else {
            signed?;
        }
    }
    Ok(out)
}

/// Re-sign the file at `path` in place: `Ok(None)` if it isn't a Mach-O,
/// so the caller can walk a tree and count what it signed. Nothing is
/// written when no slice was re-signed.
///
/// # Errors
///
/// The refusal from [`sign`], or an I/O error, as a message.
pub fn sign_file(path: &std::path::Path) -> Result<Option<Signed>, String> {
    let mut data = std::fs::read(path).map_err(|e| e.to_string())?;
    if !is_macho(&data) {
        return Ok(None);
    }
    let signed = sign(&mut data)?;
    if signed.slices > 0 {
        write_back(path, &data)?;
    }
    Ok(Some(signed))
}

/// The parts of the old signature the new one keeps.
struct Old {
    /// The primary CodeDirectory's flags.
    flags: u32,
    /// Whether a non-empty CMS blob (a certificate signature) is present.
    cms: bool,
    identifier: Vec<u8>,
    page_shift: u8,
    info_slot: [u8; HASH_SIZE],
}

fn sign_thin(d: &mut [u8], out: &mut Signed) -> Result<(), String> {
    match le32(d, 0)? {
        MH_MAGIC_64 => {}
        MH_MAGIC => return Err("32-bit Mach-O: not re-signed".into()),
        other => return Err(format!("not a little-endian Mach-O slice ({other:#x})")),
    }
    let filetype = le32(d, 12)?;
    if !SIGNED_FILETYPES.contains(&filetype) {
        out.skipped += 1;
        return Ok(());
    }
    let ncmds = le32(d, 16)? as usize;
    let cmds_end = MACH_HEADER_64
        .checked_add(le32(d, 20)? as usize)
        .filter(|&e| e <= d.len())
        .ok_or("load commands extend past the file")?;
    let mut at = MACH_HEADER_64;
    let mut region = None;
    let mut text = None;
    for _ in 0..ncmds {
        if at + 8 > cmds_end {
            return Err("load commands overrun sizeofcmds".into());
        }
        let cmd = le32(d, at)?;
        let size = le32(d, at + 4)? as usize;
        if size < 8 || at + size > cmds_end {
            return Err("bad load command size".into());
        }
        match cmd {
            LC_CODE_SIGNATURE => {
                if size < 16 || region.is_some() {
                    return Err("malformed LC_CODE_SIGNATURE".into());
                }
                region = Some((le32(d, at + 8)? as usize, le32(d, at + 12)? as usize));
            }
            LC_SEGMENT_64 if size >= SEGMENT_COMMAND_64 && d[at + 8..at + 24] == TEXT_SEGMENT => {
                text = Some((le64(d, at + 40)?, le64(d, at + 48)?));
            }
            _ => {}
        }
        at += size;
    }
    let (sig_off, sig_size) = region.ok_or("unsigned: no LC_CODE_SIGNATURE region to sign into")?;
    let sig_end = sig_off
        .checked_add(sig_size)
        .filter(|&e| e <= d.len())
        .ok_or("signature extends past the slice")?;
    if sig_off < cmds_end {
        return Err("signature overlaps the load commands".into());
    }
    if sig_end != d.len() {
        return Err(format!(
            "signature region ends at {sig_end:#x}, not at the end of the slice ({:#x}): \
             data after the signature would be left unsigned",
            d.len()
        ));
    }
    let text = match (text, filetype) {
        (Some(t), _) => t,
        (None, MH_EXECUTE) => return Err("executable without a __TEXT segment".into()),
        (None, _) => (0, 0),
    };
    let old = read_old(&d[sig_off..sig_end])?;
    if old.flags & CS_ADHOC != 0 && old.flags & CS_RUNTIME == 0 && !old.cms {
        out.kept += 1;
        return Ok(());
    }

    let page = 1usize << old.page_shift;
    let n_code = sig_off.div_ceil(page);
    let mut ident = old.identifier.clone();
    ident.push(0);
    let hash_offset = CD_HEADER + ident.len() + SPECIAL_SLOTS * HASH_SIZE;
    let cd_len = hash_offset + n_code * HASH_SIZE;
    let index_len = 12 + 2 * 8;
    let total = index_len + cd_len + EMPTY_REQUIREMENTS.len();
    if total > sig_size {
        return Err(format!(
            "the ad-hoc signature ({total} bytes) doesn't fit the existing signature's \
             region ({sig_size} bytes)"
        ));
    }
    let to32 = |v: usize| u32::try_from(v).map_err(|_| "signature too large".to_string());

    let mut sb = Vec::with_capacity(total);
    sb.extend_from_slice(&CSMAGIC_EMBEDDED_SIGNATURE.to_be_bytes());
    sb.extend_from_slice(&to32(total)?.to_be_bytes());
    sb.extend_from_slice(&2u32.to_be_bytes());
    for (slot, offset) in [
        (CSSLOT_CODEDIRECTORY, index_len),
        (CSSLOT_REQUIREMENTS, index_len + cd_len),
    ] {
        sb.extend_from_slice(&slot.to_be_bytes());
        sb.extend_from_slice(&to32(offset)?.to_be_bytes());
    }

    let mut cd = Vec::with_capacity(cd_len);
    for v in [
        CSMAGIC_CODEDIRECTORY,
        to32(cd_len)?,
        CD_VERSION,
        CS_ADHOC,
        to32(hash_offset)?,
        to32(CD_HEADER)?,
        to32(SPECIAL_SLOTS)?,
        to32(n_code)?,
        to32(sig_off)?,
    ] {
        cd.extend_from_slice(&v.to_be_bytes());
    }
    cd.extend_from_slice(&[HASH_SIZE as u8, CS_HASHTYPE_SHA256, 0, old.page_shift]);
    // spare2, scatterOffset, teamOffset, spare3, codeLimit64 (0: codeLimit
    // holds it).
    cd.extend_from_slice(&[0u8; 4 * 4 + 8]);
    let exec_flags = if filetype == MH_EXECUTE {
        CS_EXECSEG_MAIN_BINARY
    } else {
        0
    };
    for v in [text.0, text.1, exec_flags] {
        cd.extend_from_slice(&v.to_be_bytes());
    }
    debug_assert_eq!(cd.len(), CD_HEADER);
    cd.extend_from_slice(&ident);
    // Special slots are stored in reverse: slot 2, then slot 1.
    cd.extend_from_slice(&Sha256::digest(EMPTY_REQUIREMENTS));
    cd.extend_from_slice(&old.info_slot);
    debug_assert_eq!(cd.len(), hash_offset);
    for chunk in d[..sig_off].chunks(page) {
        cd.extend_from_slice(&Sha256::digest(chunk));
    }
    debug_assert_eq!(cd.len(), cd_len);
    sb.extend_from_slice(&cd);
    sb.extend_from_slice(&EMPTY_REQUIREMENTS);
    debug_assert_eq!(sb.len(), total);

    let region = &mut d[sig_off..sig_end];
    region.fill(0);
    region[..total].copy_from_slice(&sb);
    out.slices += 1;
    if out.identifier.is_empty() {
        out.identifier = String::from_utf8_lossy(&old.identifier).into_owned();
    }
    Ok(())
}

/// Read the identifier, page size and Info.plist slot of the signature in
/// `sig`, whatever signed it: ad-hoc, the linker or a certificate.
fn read_old(sig: &[u8]) -> Result<Old, String> {
    if be32(sig, 0)? != CSMAGIC_EMBEDDED_SIGNATURE {
        return Err("LC_CODE_SIGNATURE does not point at an embedded signature".into());
    }
    let count = be32(sig, 8)? as usize;
    if count > MAX_BLOBS || 12 + count * 8 > sig.len() {
        return Err(format!("signature index of {count} blobs is malformed"));
    }
    let mut primary = None;
    let mut cms = false;
    let mut info_slot = [0u8; HASH_SIZE];
    for i in 0..count {
        let ty = be32(sig, 12 + i * 8)?;
        let off = be32(sig, 16 + i * 8)? as usize;
        if ty == CSSLOT_SIGNATURESLOT {
            cms |= be32(sig, off.saturating_add(4))? > 8;
            continue;
        }
        let is_cd = ty == CSSLOT_CODEDIRECTORY
            || (CSSLOT_ALTERNATE_CODEDIRECTORIES..CSSLOT_ALTERNATE_CODEDIRECTORY_LIMIT)
                .contains(&ty);
        if !is_cd {
            continue;
        }
        let cd = code_directory(sig, off).map_err(|e| format!("slot {ty:#x}: {e}"))?;
        if ty == CSSLOT_CODEDIRECTORY {
            primary = Some(cd.clone());
        }
        let (hash_type, hash_size) = (cd[37], cd[36] as usize);
        let special = be32(&cd, 24)?;
        let hash_offset = be32(&cd, 16)? as usize;
        if hash_type == CS_HASHTYPE_SHA256 && hash_size == HASH_SIZE && special >= 1 {
            let slot = hash_offset
                .checked_sub(HASH_SIZE)
                .and_then(|at| cd.get(at..at + HASH_SIZE))
                .ok_or("Info.plist slot out of bounds")?;
            info_slot.copy_from_slice(slot);
        }
    }
    let cd = primary.ok_or("signature has no CodeDirectory")?;
    let ident_at = be32(&cd, 20)? as usize;
    let identifier = cd
        .get(ident_at..)
        .and_then(|rest| {
            rest.iter()
                .position(|&b| b == 0)
                .map(|n| rest[..n].to_vec())
        })
        .filter(|id| !id.is_empty())
        .ok_or("CodeDirectory identifier is missing or unterminated")?;
    let page_shift = cd[39];
    if !(12..=16).contains(&page_shift) {
        return Err(format!(
            "CodeDirectory page size 2^{page_shift} is not one this signer writes (2^12..2^16)"
        ));
    }
    Ok(Old {
        flags: be32(&cd, 12)?,
        cms,
        identifier,
        page_shift,
        info_slot,
    })
}

/// The CodeDirectory blob at `off` in `sig`, bounds-checked.
fn code_directory(sig: &[u8], off: usize) -> Result<Vec<u8>, String> {
    if be32(sig, off)? != CSMAGIC_CODEDIRECTORY {
        return Err("not a CodeDirectory".into());
    }
    let len = be32(sig, off + 4)? as usize;
    if len < 44 {
        return Err("CodeDirectory too short".into());
    }
    sig.get(off..off.saturating_add(len))
        .map(<[u8]>::to_vec)
        .ok_or_else(|| "CodeDirectory extends past the signature".into())
}

#[cfg(test)]
mod tests {
    use super::super::tests::{fat, synth};
    use super::super::{CS_LINKER_SIGNED, Mode, process};
    use super::*;

    /// Grow the signature region of a thin `synth` file by `extra` bytes, as
    /// `codesign` reserves room.
    fn with_room(mut d: Vec<u8>, extra: usize) -> Vec<u8> {
        let size = u32::from_le_bytes(d[44..48].try_into().unwrap()) as usize + extra;
        d[44..48].copy_from_slice(&(size as u32).to_le_bytes());
        d.resize(d.len() + extra, 0);
        d
    }

    /// A certificate-signed, hardened input: SHA-1 and SHA-256 directories,
    /// `CS_RUNTIME`, and a CMS blob.
    fn vendor(code_len: usize) -> Vec<u8> {
        synth(code_len, CS_RUNTIME, &[1, 2], Some(4000))
    }

    /// The flags, blob slots and identifier of the signature in a thin file.
    fn describe(d: &[u8]) -> (u32, Vec<u32>, String) {
        let off = le32(d, 40).unwrap() as usize;
        let count = be32(d, off + 8).unwrap() as usize;
        let slots: Vec<u32> = (0..count)
            .map(|i| be32(d, off + 12 + i * 8).unwrap())
            .collect();
        let cd = off + be32(d, off + 16).unwrap() as usize;
        let ident = cd + be32(d, cd + 20).unwrap() as usize;
        let end = d[ident..].iter().position(|&b| b == 0).unwrap();
        (
            be32(d, cd + 12).unwrap(),
            slots,
            String::from_utf8(d[ident..ident + end].to_vec()).unwrap(),
        )
    }

    #[test]
    fn a_certificate_signed_hardened_file_becomes_ad_hoc() {
        let mut d = vendor(5 * 4096 + 300);
        let len = d.len();
        let signed = sign(&mut d).unwrap();
        assert_eq!((signed.slices, signed.identifier.as_str()), (1, "t"));
        assert_eq!(d.len(), len, "never grown");
        let (flags, slots, ident) = describe(&d);
        assert_eq!(flags, CS_ADHOC, "no CS_RUNTIME, nothing else");
        assert_eq!(slots, vec![CSSLOT_CODEDIRECTORY, CSSLOT_REQUIREMENTS]);
        assert_eq!(ident, "t");
        // The crate's own checker agrees: ad-hoc, every code slot current,
        // no CMS.
        assert_eq!(process(&mut d, Mode::Check).unwrap().stale_slots, 0);
    }

    #[test]
    fn ad_hoc_and_linker_signed_inputs_without_the_runtime_are_kept() {
        for flags in [CS_ADHOC, CS_ADHOC | CS_LINKER_SIGNED] {
            let mut d = synth(3 * 4096, flags, &[2], None);
            let before = d.clone();
            let signed = sign(&mut d).unwrap();
            assert_eq!((signed.slices, signed.kept), (0, 1), "{flags:#x}");
            assert_eq!(d, before, "{flags:#x}: never rewritten");
        }
    }

    #[test]
    fn an_ad_hoc_hardened_file_with_room_is_re_signed() {
        // `codesign -s - -o runtime` reserves room; the runtime flag goes.
        let mut d = with_room(synth(3 * 4096, CS_ADHOC | CS_RUNTIME, &[2], None), 256);
        assert_eq!(sign(&mut d).unwrap().slices, 1);
        assert_eq!(describe(&d).0, CS_ADHOC);
        assert_eq!(process(&mut d, Mode::Check).unwrap().stale_slots, 0);
    }

    #[test]
    fn a_signature_that_would_not_fit_is_refused() {
        // A hardened signature with one directory and no CMS blob leaves no
        // room for the requirements and special slots.
        let mut d = synth(3 * 4096, CS_ADHOC | CS_RUNTIME, &[2], None);
        let e = sign(&mut d).unwrap_err();
        assert!(e.contains("doesn't fit"), "{e}");
    }

    #[test]
    fn a_signature_that_does_not_end_the_slice_is_refused() {
        let mut d = vendor(2 * 4096);
        d.extend_from_slice(&[0u8; 64]);
        let e = sign(&mut d).unwrap_err();
        assert!(e.contains("not at the end"), "{e}");
    }

    #[test]
    fn an_executable_without_text_is_refused_and_a_dylib_is_not() {
        let mut d = vendor(2 * 4096);
        d[16..20].copy_from_slice(&1u32.to_le_bytes()); // only LC_CODE_SIGNATURE
        let e = sign(&mut d.clone()).unwrap_err();
        assert!(e.contains("__TEXT"), "{e}");
        // An executable already ad-hoc without the runtime isn't kept
        // without `__TEXT` either: the structure is checked first.
        let mut adhoc = synth(2 * 4096, CS_ADHOC, &[2], None);
        adhoc[16..20].copy_from_slice(&1u32.to_le_bytes());
        let e = sign(&mut adhoc.clone()).unwrap_err();
        assert!(e.contains("__TEXT"), "{e}");
        d[12..16].copy_from_slice(&6u32.to_le_bytes()); // MH_DYLIB
        assert_eq!(sign(&mut d).unwrap().slices, 1);
        adhoc[12..16].copy_from_slice(&6u32.to_le_bytes());
        assert_eq!(sign(&mut adhoc).unwrap().kept, 1);
    }

    #[test]
    fn the_output_is_a_pure_function_of_the_input() {
        let input = vendor(7 * 4096 + 11);
        let (mut a, mut b) = (input.clone(), input.clone());
        sign(&mut a).unwrap();
        sign(&mut b).unwrap();
        assert_eq!(a, b);
        // Re-signing devcroft's own output changes nothing.
        let mut again = a.clone();
        sign(&mut again).unwrap();
        assert_eq!(again, a);
    }

    #[test]
    fn the_old_page_size_is_kept() {
        let mut d = vendor(9 * 4096);
        let off = le32(&d, 40).unwrap() as usize;
        let n_before = |d: &[u8]| {
            let cd = off + be32(d, off + 16).unwrap() as usize;
            (be32(d, cd + 28).unwrap(), d[cd + 39])
        };
        let before = n_before(&d);
        sign(&mut d).unwrap();
        assert_eq!(n_before(&d), before);
    }

    #[test]
    fn a_fat_file_is_re_signed_per_slice() {
        let mut d = fat(&[vendor(4096), vendor(3 * 4096)]);
        let signed = sign(&mut d).unwrap();
        assert_eq!(signed.slices, 2);
        let r = process(&mut d, Mode::Check).unwrap();
        assert_eq!((r.slices, r.stale_slots), (2, 0));
    }

    #[test]
    fn an_object_file_is_left_alone() {
        let mut d = vendor(4096);
        d[12..16].copy_from_slice(&1u32.to_le_bytes()); // MH_OBJECT
        let before = d.clone();
        let signed = sign(&mut d).unwrap();
        assert_eq!((signed.slices, signed.skipped), (0, 1));
        assert_eq!(d, before);
    }

    #[test]
    fn malformed_and_truncated_files_are_refused_without_panicking() {
        let good = vendor(2 * 4096);
        let sig_off = le32(&good, 40).unwrap() as usize;
        let mut cases: Vec<(&str, Vec<u8>)> = Vec::new();
        for n in [0, 3, 20, 40, sig_off + 10] {
            cases.push(("truncated", good[..n].to_vec()));
        }
        let mut d = good.clone();
        d[16..20].copy_from_slice(&1000u32.to_le_bytes());
        cases.push(("ncmds", d));
        let mut d = good.clone();
        d[36..40].copy_from_slice(&0u32.to_le_bytes());
        cases.push(("cmdsize", d));
        let mut d = good.clone();
        d[40..44].copy_from_slice(&(good.len() as u32).to_le_bytes());
        cases.push(("dataoff", d));
        let mut d = good.clone();
        d[sig_off + 8..sig_off + 12].copy_from_slice(&u32::MAX.to_be_bytes());
        cases.push(("blob count", d));
        let mut d = good.clone();
        d[sig_off..sig_off + 4].copy_from_slice(&0u32.to_be_bytes());
        cases.push(("superblob magic", d));
        let mut d = good.clone();
        d[16..20].copy_from_slice(&0u32.to_le_bytes());
        cases.push(("unsigned", d));
        let mut d = good.clone();
        d[0..4].copy_from_slice(&MH_MAGIC.to_le_bytes());
        cases.push(("32-bit", d));
        let mut d = good.clone();
        let cd = sig_off + be32(&good, sig_off + 16).unwrap() as usize;
        d[cd + 39] = 0;
        cases.push(("page size", d));
        let mut d = fat(std::slice::from_ref(&good));
        d[8 + 8..8 + 12].copy_from_slice(&u32::MAX.to_be_bytes());
        cases.push(("fat offset", d));
        for (what, mut d) in cases {
            assert!(sign(&mut d).is_err(), "{what} was accepted");
        }
    }

    #[test]
    fn sign_file_skips_what_is_not_mach_o_and_rewrites_what_is() {
        let dir = std::env::temp_dir().join(format!("dc-adhoc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("script"), b"#!/bin/sh\n").unwrap();
        assert_eq!(sign_file(&dir.join("script")).unwrap(), None);
        let bin = dir.join("agent");
        std::fs::write(&bin, vendor(2 * 4096)).unwrap();
        assert_eq!(sign_file(&bin).unwrap().unwrap().slices, 1);
        assert_eq!(describe(&std::fs::read(&bin).unwrap()).0, CS_ADHOC);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_member_named_like_the_old_temporary_survives_signing() {
        let dir = std::env::temp_dir().join(format!("dc-adhoc-tmp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("agent");
        std::fs::write(&bin, vendor(2 * 4096)).unwrap();
        let neighbour = dir.join("agent.devcroft-sign");
        std::fs::write(&neighbour, b"an archive member").unwrap();
        assert_eq!(sign_file(&bin).unwrap().unwrap().slices, 1);
        assert_eq!(std::fs::read(&neighbour).unwrap(), b"an archive member");
        let mut names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        names.sort();
        assert_eq!(names, ["agent", "agent.devcroft-sign"], "no temporary left");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
