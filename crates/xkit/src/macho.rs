//! Mach-O images and Apple code signatures.
//!
//! Upstream hands signing to a native library; here it is built from Apple's
//! own `kern/cs_blobs.h` and `mach-o/loader.h`: an `LC_CODE_SIGNATURE` SuperBlob
//! holding a SHA-256 CodeDirectory (plus a SHA-1 alternate for older systems),
//! the entitlements blob, and a CMS detached signature over the code directory.
//! The iOS toolchain builds thin 64-bit little-endian images, so those are what
//! this signs; anything else reports [`crate::Error::Unsupported`].

use std::path::Path;

use openssl::hash::{Hasher, MessageDigest};
use openssl::pkcs7::{Pkcs7, Pkcs7Flags};
use openssl::pkey::PKey;
use openssl::stack::Stack;
use openssl::x509::X509;

use crate::{Error, Result};

/// `LC_CODE_SIGNATURE`: the `linkedit_data_command` carrying the signature.
pub const LC_CODE_SIGNATURE: u32 = 0x1d;
const LC_SYMTAB: u32 = 0x2;
const LC_DYSYMTAB: u32 = 0xb;
const LC_SEGMENT_64: u32 = 0x19;
const LC_DYLD_INFO: u32 = 0x22;
const LC_DYLD_INFO_ONLY: u32 = 0x80000022;
const MH_MAGIC_64: u32 = 0xfeed_facf;

/// `mach_header_64` is 32 bytes; load commands follow it.
const HEADER: usize = 32;
/// A `linkedit_data_command` is 16 bytes.
const SIGNATURE_CMD_SIZE: usize = 16;
/// `segment_command_64` is 72 bytes, followed by 80-byte section entries.
const SEGMENT_SIZE: usize = 72;
const SECTION_SIZE: usize = 80;

// Blob magics from kern/cs_blobs.h.
const CSMAGIC_CODEDIRECTORY: u32 = 0xfade_0c02;
const CSMAGIC_EMBEDDED_SIGNATURE: u32 = 0xfade_0cc0;
const CSMAGIC_BLOBWRAPPER: u32 = 0xfade_0b01;
const CSMAGIC_ENTITLEMENTS: u32 = 0xfade_7171;

// SuperBlob slot indices.
const SLOT_CODEDIRECTORY: u32 = 0;
const SLOT_ENTITLEMENTS: u32 = 5;
const SLOT_ALTERNATE_CODEDIRECTORY: u32 = 0x1000;
const SLOT_CMS: u32 = 0x10000;

// CodeDirectory flags.
const CS_ADHOC: u32 = 0x2;
const CS_KILL: u32 = 0x200;

/// CodeDirectory version 0x20400 — what Xcode writes: team identifier, 64-bit
/// code limit and an executable-segment description. Fixed header: 88 bytes.
const CD_VERSION: u32 = 0x20400;
const CD_HEADER: usize = 88;
/// Special slots -1 … -6, of which slot -6 carries the entitlements digest the
/// kernel checks against the embedded entitlements blob.
const CD_SPECIAL_SLOTS: usize = 6;
const SPECIAL_ENTITLEMENTS: usize = 6;

/// iOS on A12 and later runs on 16 KiB pages and iOS 26 requires binaries
/// aligned to it, so signatures are built with 16 KiB code pages.
pub const DEFAULT_PAGE_SIZE: u32 = 16 * 1024;

/// Everything one signature is derived from.
#[derive(Default)]
pub struct Signing<'a> {
    /// The image identifier: the bundle ID of the enclosing bundle.
    pub identifier: &'a str,
    /// The 10-character team identifier, written into the code directory.
    pub team_id: Option<&'a str>,
    /// Entitlements as an XML plist.
    pub entitlements: Option<&'a [u8]>,
    /// Certificate DER and private key PEM; `None` signs ad-hoc.
    pub identity: Option<(&'a [u8], &'a str)>,
    /// Code-page size; 0 selects [`DEFAULT_PAGE_SIZE`].
    pub page_size: u32,
}

impl Signing<'_> {
    fn page_size(&self) -> u32 {
        if self.page_size == 0 {
            DEFAULT_PAGE_SIZE
        } else {
            self.page_size
        }
    }
}

/// Sign the Mach-O at `path` in place.
pub fn sign_file(path: &Path, signing: &Signing) -> Result<()> {
    let mut bytes = std::fs::read(path)
        .map_err(|e| Error::msg(format!("cannot read {}: {e}", path.display())))?;
    sign_bytes(&mut bytes, signing)?;
    std::fs::write(path, &bytes)
        .map_err(|e| Error::msg(format!("cannot write {}: {e}", path.display())))?;
    Ok(())
}

/// Replace (or add) the code signature of an in-memory Mach-O image.
pub fn sign_bytes(bytes: &mut Vec<u8>, signing: &Signing) -> Result<()> {
    let image = MachO::parse(bytes)?;
    // The hash covers the file up to where the old signature started, so drop
    // it first and reuse the space.
    let limit = image
        .signature_range(bytes)
        .map(|(off, _)| off)
        .unwrap_or(bytes.len());
    bytes.truncate(limit);
    // Adding a load command moves file content, so it has to happen before the
    // signed bytes are final.
    image.add_signature_command(bytes)?;
    let code_limit = align(bytes.len(), 16);
    bytes.resize(code_limit, 0);
    // The code directory hashes the load commands, and they hold the signature's
    // own offset and length, so both fields have to be final before hashing.
    // Nothing inside a signature depends on the command table, so a probe pass
    // reports the length the real pass will produce.
    image.set_signature(bytes, code_limit, 0)?;
    let probe = build_signature(bytes, signing)?;
    image.set_signature(bytes, code_limit, probe.len())?;
    let signature = build_signature(bytes, signing)?;
    if signature.len() != probe.len() {
        return Err(Error::msg("signature length is not stable across passes"));
    }
    bytes.extend_from_slice(&signature);
    Ok(())
}

/// True when `bytes` starts with a Mach-O image this module can sign.
pub fn is_macho(bytes: &[u8]) -> bool {
    MachO::parse(bytes).is_ok()
}

/// True when the image carries a code signature; `None` when it is not a Mach-O.
pub fn check_signed(bytes: &[u8]) -> Option<bool> {
    if u32le(bytes, 0)? == MH_MAGIC_64 {
        return MachO::parse(bytes)
            .ok()
            .map(|image| image.signature_range(bytes).is_some());
    }
    check_other_arch(bytes)
}

/// 32-bit and fat images are recognised for detection, never signed.
fn check_other_arch(bytes: &[u8]) -> Option<bool> {
    let magic = u32be(bytes, 0)?;
    match magic {
        // MH_MAGIC / MH_CIGAM: a 32-bit image; its commands sit at offset 28.
        0xfeed_face | 0xcefa_edfe => {
            let ncmds = u32le(bytes, 12)? as usize;
            let mut off = 28usize;
            for _ in 0..ncmds {
                let cmd = u32le(bytes, off)?;
                let size = u32le(bytes, off + 4)? as usize;
                if size < 8 {
                    return Some(false);
                }
                if cmd == LC_CODE_SIGNATURE {
                    return Some(true);
                }
                off += size;
            }
            Some(false)
        }
        // Fat binary: ask the first slice. `fat_arch` is 20 bytes for 32-bit
        // offsets, 32 for the (…bf) variant.
        0xcafe_babe | 0xbeba_feca | 0xcafe_babf | 0xbfeb_afec => {
            let nfat = u32be(bytes, 4)? as usize;
            let stride = if magic == 0xcafe_babf || magic == 0xbfeb_afec {
                32
            } else {
                20
            };
            let off = u32be(bytes, 8 + nfat.checked_mul(stride)? + 4)? as usize;
            check_signed(bytes.get(off..)?)
        }
        _ => None,
    }
}

/// The blobs of an embedded signature, in slot order.
pub fn blobs(signature: &[u8]) -> Option<Vec<(u32, &[u8])>> {
    if u32be(signature, 0)? != CSMAGIC_EMBEDDED_SIGNATURE {
        return None;
    }
    let count = u32be(signature, 8)? as usize;
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let kind = u32be(signature, 12 + i * 8)?;
        let offset = u32be(signature, 16 + i * 8)? as usize;
        let length = u32be(signature, offset + 4)? as usize;
        out.push((kind, signature.get(offset..offset.checked_add(length)?)?));
    }
    Some(out)
}

/// The signature `LC_CODE_SIGNATURE` points at.
pub fn signature_of(bytes: &[u8]) -> Option<&[u8]> {
    let (off, len) = MachO::parse(bytes).ok()?.signature_range(bytes)?;
    bytes.get(off..off + len)
}

/// The parts of a code directory a verifier cares about.
pub struct CodeDirectory<'a> {
    pub version: u32,
    pub flags: u32,
    pub identifier: &'a str,
    pub team_id: Option<&'a str>,
    pub hash_size: u8,
    pub hash_type: u8,
    /// Code-page size as the power of two stored in the blob.
    pub page_size: u8,
    pub code_limit: u64,
    pub n_special_slots: u32,
    pub n_code_slots: u32,
    /// The page hashes: `n_code_slots` of them, `hash_size` bytes each.
    pub page_hashes: &'a [u8],
    /// The special-slot hashes in memory order: slot `-n` first, slot `-1` last.
    pub special_hashes: &'a [u8],
}

/// Read a code directory blob.
pub fn code_directory(blob: &[u8]) -> Option<CodeDirectory<'_>> {
    if u32be(blob, 0)? != CSMAGIC_CODEDIRECTORY {
        return None;
    }
    let version = u32be(blob, 8)?;
    let hash_offset = u32be(blob, 16)? as usize;
    let n_special = u32be(blob, 24)?;
    let n_code = u32be(blob, 28)?;
    let mut code_limit = u32be(blob, 32)? as u64;
    let hash_size = *blob.get(36)? as usize;
    let hash_type = *blob.get(37)?;
    let page_size = *blob.get(39)?;
    let team_offset = if version >= 0x20200 {
        u32be(blob, 48)?
    } else {
        0
    };
    if version >= 0x20300 {
        code_limit = u64be(blob, 56).unwrap_or(code_limit);
    }
    let specials_start = hash_offset.checked_sub(n_special as usize * hash_size)?;
    let specials = blob.get(specials_start..hash_offset)?;
    let pages = blob.get(hash_offset..hash_offset + n_code as usize * hash_size)?;
    Some(CodeDirectory {
        version,
        flags: u32be(blob, 12)?,
        identifier: cstr(blob, u32be(blob, 20)? as usize),
        team_id: (team_offset > 0).then(|| cstr(blob, team_offset as usize)),
        hash_size: hash_size as u8,
        hash_type,
        page_size,
        code_limit,
        n_special_slots: n_special,
        n_code_slots: n_code,
        page_hashes: pages,
        special_hashes: specials,
    })
}

fn cstr(bytes: &[u8], offset: usize) -> &str {
    let tail = bytes.get(offset..).unwrap_or_default();
    let end = tail.iter().position(|b| *b == 0).unwrap_or(tail.len());
    std::str::from_utf8(&tail[..end]).unwrap_or_default()
}

/// A parsed thin 64-bit little-endian Mach-O header.
pub struct MachO {
    ncmds: usize,
    sizeofcmds: usize,
    signature_cmd: Option<usize>,
    linkedit_cmd: Option<usize>,
}

impl MachO {
    pub fn parse(bytes: &[u8]) -> Result<MachO> {
        let bad = || Error::msg("not a 64-bit little-endian Mach-O image");
        if u32le(bytes, 0).ok_or_else(bad)? != MH_MAGIC_64 {
            return Err(bad());
        }
        let ncmds = u32le(bytes, 16).ok_or_else(bad)? as usize;
        let sizeofcmds = u32le(bytes, 20).ok_or_else(bad)? as usize;
        let mut image = MachO {
            ncmds,
            sizeofcmds,
            signature_cmd: None,
            linkedit_cmd: None,
        };
        let mut off = HEADER;
        for _ in 0..ncmds {
            let cmd = u32le(bytes, off).ok_or_else(bad)?;
            let size = u32le(bytes, off + 4).ok_or_else(bad)? as usize;
            if size < 8 || off + size > bytes.len() {
                return Err(bad());
            }
            match cmd {
                LC_CODE_SIGNATURE => image.signature_cmd = Some(off),
                LC_SEGMENT_64 if segment_name(bytes, off).as_deref() == Some("__LINKEDIT") => {
                    image.linkedit_cmd = Some(off);
                }
                _ => {}
            }
            off += size;
        }
        Ok(image)
    }

    /// Where `LC_CODE_SIGNATURE` points, when the image has one.
    fn signature_range(&self, bytes: &[u8]) -> Option<(usize, usize)> {
        let cmd = self.signature_cmd?;
        let off = u32le(bytes, cmd + 8)? as usize;
        let len = u32le(bytes, cmd + 12)? as usize;
        (off > 0 && off + len <= bytes.len()).then_some((off, len))
    }

    /// Append an `LC_CODE_SIGNATURE` command to an image that has none.
    ///
    /// The command goes at the end of the command table, which pushes every byte
    /// of file content after it up by one command size, so each file offset in
    /// the image moves with it.
    fn add_signature_command(&self, bytes: &mut Vec<u8>) -> Result<()> {
        if self.signature_cmd.is_some() {
            return Ok(());
        }
        let at = HEADER + self.sizeofcmds;
        if at > bytes.len() {
            return Err(Error::msg(
                "Mach-O load commands run past the end of the file",
            ));
        }
        bytes.splice(at..at, std::iter::repeat_n(0, SIGNATURE_CMD_SIZE));
        put_u32(bytes, 16, (self.ncmds + 1) as u32);
        put_u32(bytes, 20, (self.sizeofcmds + SIGNATURE_CMD_SIZE) as u32);
        let mut off = HEADER;
        for _ in 0..self.ncmds {
            let cmd = u32le(bytes, off).unwrap_or_default();
            let size = u32le(bytes, off + 4).unwrap_or_default() as usize;
            if size < 8 {
                break;
            }
            shift_file_offsets(cmd, bytes, off, SIGNATURE_CMD_SIZE);
            off += size;
        }
        put_u32(bytes, at, LC_CODE_SIGNATURE);
        put_u32(bytes, at + 4, SIGNATURE_CMD_SIZE as u32);
        Ok(())
    }

    /// Point the signature command at the new signature, and grow `__LINKEDIT`
    /// to cover it: the kernel maps the segment, and the loader validates that
    /// the signature lies inside it.
    fn set_signature(&self, bytes: &mut [u8], dataoff: usize, len: usize) -> Result<()> {
        let cmd = self.signature_cmd.unwrap_or(HEADER + self.sizeofcmds);
        put_u32(bytes, cmd + 8, dataoff as u32);
        put_u32(bytes, cmd + 12, len as u32);
        if let Some(seg) = self.linkedit_cmd {
            let fileoff = u64le(bytes, seg + 40).unwrap_or(0) as usize;
            let end = dataoff + len;
            if end > fileoff {
                put_u64(bytes, seg + 48, (end - fileoff) as u64);
            }
        }
        Ok(())
    }
}

/// Add `delta` to every field of a load command that holds a file offset.
fn shift_file_offsets(cmd: u32, bytes: &mut [u8], at: usize, delta: usize) {
    match cmd {
        LC_SEGMENT_64 => {
            shift_u64(bytes, at + 40, delta);
            let nsects = u32le(bytes, at + 64).unwrap_or(0) as usize;
            for i in 0..nsects {
                shift_u32(bytes, at + SEGMENT_SIZE + i * SECTION_SIZE + 48, delta);
            }
        }
        LC_SYMTAB => {
            shift_u32(bytes, at + 8, delta);
            shift_u32(bytes, at + 16, delta);
        }
        LC_DYSYMTAB => {
            for field in [32usize, 40, 48, 56, 64, 72] {
                shift_u32(bytes, at + field, delta);
            }
        }
        LC_DYLD_INFO | LC_DYLD_INFO_ONLY => {
            // Each entry is an (offset, size) pair: the offsets are 8 bytes apart.
            for field in [8usize, 16, 24, 32, 40] {
                shift_u32(bytes, at + field, delta);
            }
        }
        // Every `linkedit_data_command` names exactly one file offset:
        // signature, split info, function starts, data-in-code, code-signing
        // DRs, linker hints, exports trie, chained fixups.
        0x1d | 0x1e | 0x26 | 0x29 | 0x2b | 0x2e | 0x8000_0033 | 0x8000_0034 => {
            shift_u32(bytes, at + 8, delta);
        }
        // LC_ENCRYPTION_INFO(_64) `cryptoff`.
        0x21 | 0x2c => shift_u32(bytes, at + 8, delta),
        // LC_MAIN `entryoff`.
        0x8000_0028 => shift_u64(bytes, at + 8, delta),
        _ => {}
    }
}

fn shift_u32(bytes: &mut [u8], at: usize, delta: usize) {
    if let Some(v) = u32le(bytes, at) {
        if v > 0 {
            put_u32(bytes, at, v + delta as u32);
        }
    }
}

fn shift_u64(bytes: &mut [u8], at: usize, delta: usize) {
    if let Some(v) = u64le(bytes, at) {
        if v > 0 {
            put_u64(bytes, at, v + delta as u64);
        }
    }
}

fn segment_name(bytes: &[u8], at: usize) -> Option<String> {
    let name = bytes.get(at + 8..at + 24)?;
    let end = name.iter().position(|b| *b == 0).unwrap_or(name.len());
    Some(String::from_utf8_lossy(&name[..end]).into_owned())
}

/// Assemble the embedded signature: the code directory, the entitlements and,
/// for a real identity, a CMS signature over the code directory.
fn build_signature(code: &[u8], signing: &Signing) -> Result<Vec<u8>> {
    let entitlements = signing.entitlements.map(|e| blob(CSMAGIC_ENTITLEMENTS, e));
    let directory = code_directory_blob(code, signing, HashAlg::Sha256, entitlements.as_deref());
    let mut parts = vec![(SLOT_CODEDIRECTORY, directory.clone())];
    if let Some(ent) = &entitlements {
        parts.push((SLOT_ENTITLEMENTS, ent.clone()));
    }
    // Older systems only know SHA-1. The alternate keeps an image readable
    // there without changing the SHA-256 digest a modern device validates.
    parts.push((
        SLOT_ALTERNATE_CODEDIRECTORY,
        code_directory_blob(code, signing, HashAlg::Sha1, entitlements.as_deref()),
    ));
    if let Some((der, key_pem)) = signing.identity {
        parts.push((
            SLOT_CMS,
            blob(CSMAGIC_BLOBWRAPPER, &cms(&directory, der, key_pem)?),
        ));
    }
    Ok(super_blob(&parts))
}

fn code_directory_blob(
    code: &[u8],
    signing: &Signing,
    alg: HashAlg,
    entitlements: Option<&[u8]>,
) -> Vec<u8> {
    let ident = signing.identifier.as_bytes();
    let team = signing.team_id.unwrap_or_default().as_bytes();
    let ident_offset = align(CD_HEADER, 16);
    let after_ident = align(ident_offset + ident.len() + 1, 16);
    let team_offset = (!team.is_empty()).then_some(after_ident);
    let after_team = team_offset.map_or(after_ident, |at| align(at + team.len() + 1, 16));
    let hash_size = alg.size();
    let hash_offset = align(after_team + CD_SPECIAL_SLOTS * hash_size, 16);

    let limit = code.len();
    let page_size = signing.page_size() as usize;
    let pages = limit.div_ceil(page_size);
    let total = hash_offset + pages * hash_size;
    let mut out = vec![0u8; total];

    put_be_u32(&mut out, 0, CSMAGIC_CODEDIRECTORY);
    put_be_u32(&mut out, 4, total as u32);
    put_be_u32(&mut out, 8, CD_VERSION);
    let flags = CS_KILL
        | if signing.identity.is_none() {
            CS_ADHOC
        } else {
            0
        };
    put_be_u32(&mut out, 12, flags);
    put_be_u32(&mut out, 16, hash_offset as u32);
    put_be_u32(&mut out, 20, ident_offset as u32);
    put_be_u32(&mut out, 24, CD_SPECIAL_SLOTS as u32);
    put_be_u32(&mut out, 28, pages as u32);
    put_be_u32(&mut out, 32, limit as u32);
    out[36] = hash_size as u8;
    out[37] = alg.id();
    out[38] = 0; // platform: not a platform binary
    out[39] = signing.page_size().trailing_zeros() as u8;
    put_be_u32(&mut out, 48, team_offset.unwrap_or(0) as u32);
    put_be_u64(&mut out, 56, limit as u64);
    out[ident_offset..ident_offset + ident.len()].copy_from_slice(ident);
    if let Some(at) = team_offset {
        out[at..at + team.len()].copy_from_slice(team);
    }

    // Special slots run backwards from the page hashes: slot -k lives at
    // hash_offset - k*hash_size.
    if let Some(entitlements) = entitlements {
        let at = hash_offset - SPECIAL_ENTITLEMENTS * hash_size;
        out[at..at + hash_size].copy_from_slice(&alg.hash(entitlements));
    }
    for page in 0..pages {
        let from = (page * page_size).min(limit);
        let to = ((page + 1) * page_size).min(limit);
        let at = hash_offset + page * hash_size;
        out[at..at + hash_size].copy_from_slice(&alg.hash(&code[from..to]));
    }
    out
}

/// A detached PKCS#7 signature over the code directory, as Apple's verifier
/// expects it.
fn cms(directory: &[u8], cert_der: &[u8], key_pem: &str) -> Result<Vec<u8>> {
    let cert = X509::from_der(cert_der)?;
    let key = PKey::private_key_from_pem(key_pem.as_bytes())?;
    // No intermediate certificates: Apple's certificate chain roots in a
    // certificate the device already trusts.
    let intermediates: Stack<X509> = Stack::new()?;
    let pkcs7 = Pkcs7::sign(
        &cert,
        &key,
        &intermediates,
        directory,
        Pkcs7Flags::DETACHED | Pkcs7Flags::BINARY | Pkcs7Flags::NOSMIMECAP,
    )?;
    let mut der = pkcs7.to_der()?;
    apple_content_type(&mut der)?;
    Ok(der)
}

/// The eight leading content bytes of the `1.2.840.113549.1.7` arc.
const OID_PKCS7: [u8; 8] = [0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x07];

/// Apple's CMS blobs declare their enveloped content as `signedData`
/// (`…1.7.2`); OpenSSL emits `data` (`…1.7.1`). The two OIDs are the same
/// length, so the last content byte is swapped in place.
fn apple_content_type(der: &mut [u8]) -> Result<()> {
    // ContentInfo ::= SEQUENCE { contentType OID, [0] SignedData }
    let (tag, _, at, _) = der_at(der, 0)?;
    if tag != 0x30 {
        return Err(Error::msg("CMS is not an ASN.1 sequence"));
    }
    let (tag, _, _, next) = der_at(der, at)?;
    if tag != 0x06 {
        return Err(Error::msg("CMS has no content type"));
    }
    let (tag, _, signed, _) = der_at(der, next)?;
    if tag != 0xA0 {
        return Err(Error::msg("CMS content is not [0] SignedData"));
    }
    let (tag, _, body, _) = der_at(der, signed)?;
    if tag != 0x30 {
        return Err(Error::msg("SignedData is not an ASN.1 sequence"));
    }
    // SignedData ::= SEQUENCE { version, digestAlgorithms, encapContentInfo, … }
    let mut at = body;
    for _ in 0..2 {
        at = der_at(der, at)?.3;
    }
    let (tag, _, encap, _) = der_at(der, at)?;
    if tag != 0x30 {
        return Err(Error::msg("encapContentInfo is not an ASN.1 sequence"));
    }
    let (tag, len, oid, end) = der_at(der, encap)?;
    if tag != 0x06 || len != OID_PKCS7.len() + 1 {
        return Err(Error::msg("encapContentInfo has no pkcs7 OID"));
    }
    if der
        .get(oid..end - 1)
        .map(|prefix| *prefix != OID_PKCS7)
        .unwrap_or(true)
    {
        return Err(Error::msg("encapContentInfo is not a pkcs7 type"));
    }
    der[end - 1] = 2;
    Ok(())
}

/// `(tag, content length, content offset, offset after the content)` at `at`.
fn der_at(bytes: &[u8], at: usize) -> Result<(u8, usize, usize, usize)> {
    let bad = || Error::msg("truncated ASN.1 in a CMS signature");
    let tag = *bytes.get(at).ok_or_else(bad)?;
    let first = *bytes.get(at + 1).ok_or_else(bad)?;
    let (len, body) = if first < 0x80 {
        (first as usize, at + 2)
    } else {
        let count = (first & 0x7f) as usize;
        if count == 0 || count > 4 {
            return Err(Error::msg("unsupported ASN.1 length in a CMS signature"));
        }
        let mut len = 0usize;
        for i in 0..count {
            len = (len << 8) | *bytes.get(at + 2 + i).ok_or_else(bad)? as usize;
        }
        (len, at + 2 + count)
    };
    if body + len > bytes.len() {
        return Err(bad());
    }
    Ok((tag, len, body, body + len))
}

/// A generic blob: magic, length, payload.
fn blob(magic: u32, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + data.len());
    out.extend_from_slice(&magic.to_be_bytes());
    out.extend_from_slice(&((8 + data.len()) as u32).to_be_bytes());
    out.extend_from_slice(data);
    out
}

/// A SuperBlob: header, one index per blob, then the blobs at 16-byte offsets.
/// Slots are emitted in ascending order, which is what the loader expects.
fn super_blob(parts: &[(u32, Vec<u8>)]) -> Vec<u8> {
    let mut parts = parts.to_vec();
    parts.sort_by_key(|(kind, _)| *kind);
    let mut offsets = Vec::with_capacity(parts.len());
    let mut off = align(12 + 8 * parts.len(), 16);
    for (_, data) in &parts {
        offsets.push(off);
        off = align(off + data.len(), 16);
    }
    let mut out = vec![0u8; off];
    put_be_u32(&mut out, 0, CSMAGIC_EMBEDDED_SIGNATURE);
    put_be_u32(&mut out, 4, off as u32);
    put_be_u32(&mut out, 8, parts.len() as u32);
    for (i, (kind, data)) in parts.iter().enumerate() {
        put_be_u32(&mut out, 12 + i * 8, *kind);
        put_be_u32(&mut out, 16 + i * 8, offsets[i] as u32);
        out[offsets[i]..offsets[i] + data.len()].copy_from_slice(data);
    }
    out
}

#[derive(Clone, Copy)]
enum HashAlg {
    Sha1,
    Sha256,
}

impl HashAlg {
    fn id(self) -> u8 {
        match self {
            HashAlg::Sha1 => 1,
            HashAlg::Sha256 => 2,
        }
    }

    fn size(self) -> usize {
        match self {
            HashAlg::Sha1 => 20,
            HashAlg::Sha256 => 32,
        }
    }

    fn hash(self, data: &[u8]) -> Vec<u8> {
        let digest = match self {
            HashAlg::Sha1 => MessageDigest::sha1(),
            HashAlg::Sha256 => MessageDigest::sha256(),
        };
        let mut hasher = Hasher::new(digest).expect("the hash algorithm is available");
        hasher.update(data).expect("hashing cannot fail");
        let digest = hasher.finish().expect("hashing cannot fail");
        digest.as_ref().to_vec()
    }
}

fn align(value: usize, to: usize) -> usize {
    value.div_ceil(to) * to
}

fn u32le(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

fn u64le(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(bytes.get(at..at + 8)?.try_into().ok()?))
}

fn u32be(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

fn u64be(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(bytes.get(at..at + 8)?.try_into().ok()?))
}

fn put_u32(bytes: &mut [u8], at: usize, value: u32) {
    if let Some(slot) = bytes.get_mut(at..at + 4) {
        slot.copy_from_slice(&value.to_le_bytes());
    }
}

fn put_u64(bytes: &mut [u8], at: usize, value: u64) {
    if let Some(slot) = bytes.get_mut(at..at + 8) {
        slot.copy_from_slice(&value.to_le_bytes());
    }
}

fn put_be_u32(bytes: &mut [u8], at: usize, value: u32) {
    if let Some(slot) = bytes.get_mut(at..at + 4) {
        slot.copy_from_slice(&value.to_be_bytes());
    }
}

fn put_be_u64(bytes: &mut [u8], at: usize, value: u64) {
    if let Some(slot) = bytes.get_mut(at..at + 8) {
        slot.copy_from_slice(&value.to_be_bytes());
    }
}
