//! Mach-O images and Apple code signatures.
//!
//! Upstream hands signing to a native library; here it is built from Apple's
//! own `kern/cs_blobs.h` and `mach-o/loader.h`: an `LC_CODE_SIGNATURE` SuperBlob
//! holding a SHA-256 CodeDirectory, XML/DER entitlements, bundle seals and a
//! CMS detached signature over the code directory.
//! It signs thin little-endian images: the 64-bit ones current iOS runs, and
//! the 32-bit armv7 of devices that stop at iOS 10. Those get the signature of
//! their era: a SHA-1 code directory over 4 KiB pages, which is what iOS 5
//! reads, under a CMS signature with a SHA-1 digest. Anything else reports an
//! error.

use std::path::Path;

use openssl::hash::{Hasher, MessageDigest};
use openssl::pkey::PKey;
use openssl::sign::Signer;
use openssl::x509::X509;

use crate::{Error, Result};

/// `LC_CODE_SIGNATURE`: the `linkedit_data_command` carrying the signature.
pub const LC_CODE_SIGNATURE: u32 = 0x1d;
const LC_SEGMENT_64: u32 = 0x19;
const LC_SEGMENT: u32 = 0x1;
const MH_MAGIC_64: u32 = 0xfeed_facf;
const MH_MAGIC: u32 = 0xfeed_face;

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
const CSMAGIC_DER_ENTITLEMENTS: u32 = 0xfade_7172;

// SuperBlob slot indices.
const SLOT_CODEDIRECTORY: u32 = 0;
const SLOT_ENTITLEMENTS: u32 = 5;
const SLOT_DER_ENTITLEMENTS: u32 = 7;
const SLOT_CMS: u32 = 0x10000;

// CodeDirectory flags.
const CS_ADHOC: u32 = 0x2;
const CS_KILL: u32 = 0x200;

/// CodeDirectory version 0x20400 — what Xcode writes: team identifier, 64-bit
/// code limit and an executable-segment description. Fixed header: 88 bytes.
const CD_VERSION: u32 = 0x20400;
const CD_HEADER: usize = 88;
/// cs_blobs.h: Info.plist=-1, requirements=-2, resources=-3,
/// XML entitlements=-5, DER entitlements=-7.
const CD_SPECIAL_SLOTS: usize = 7;
const SPECIAL_ENTITLEMENTS: usize = 5;

/// Code-page size used for the ARM64 iOS images signed by xtool.
pub const DEFAULT_PAGE_SIZE: u32 = 16 * 1024;
/// Code-page size of a 32-bit image: the 4 KiB page its kernels hash.
pub const LEGACY_PAGE_SIZE: u32 = 4 * 1024;

/// Where a thin image keeps what signing reads, by its word size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Layout {
    bits64: bool,
}

impl Layout {
    /// `mach_header_64` is 32 bytes, `mach_header` 28.
    fn header(self) -> usize {
        if self.bits64 {
            HEADER
        } else {
            28
        }
    }
    fn segment_cmd(self) -> u32 {
        if self.bits64 {
            LC_SEGMENT_64
        } else {
            LC_SEGMENT
        }
    }
    /// `segment_command` is 56 bytes and its sections 68; the 64-bit ones
    /// are 72 and 80.
    fn segment_size(self) -> usize {
        if self.bits64 {
            SEGMENT_SIZE
        } else {
            56
        }
    }
    fn section_size(self) -> usize {
        if self.bits64 {
            SECTION_SIZE
        } else {
            68
        }
    }
    fn nsects(self, b: &[u8], seg: usize) -> usize {
        u32le(b, seg + if self.bits64 { 64 } else { 48 }).unwrap_or(0) as usize
    }
    fn section_offset(self, b: &[u8], section: usize) -> usize {
        u32le(b, section + if self.bits64 { 48 } else { 40 }).unwrap_or(0) as usize
    }
    fn wide(self, b: &[u8], at64: usize, at32: usize) -> u64 {
        if self.bits64 {
            u64le(b, at64).unwrap_or(0)
        } else {
            u32le(b, at32).unwrap_or(0) as u64
        }
    }
    fn put_wide(self, b: &mut [u8], at64: usize, at32: usize, value: u64) {
        if self.bits64 {
            put_u64(b, at64, value);
        } else {
            put_u32(b, at32, value as u32);
        }
    }
    fn vmsize(self, b: &[u8], seg: usize) -> u64 {
        self.wide(b, seg + 32, seg + 28)
    }
    fn fileoff(self, b: &[u8], seg: usize) -> u64 {
        self.wide(b, seg + 40, seg + 32)
    }
    fn filesize(self, b: &[u8], seg: usize) -> u64 {
        self.wide(b, seg + 48, seg + 36)
    }
    fn page_size(self) -> u32 {
        if self.bits64 {
            DEFAULT_PAGE_SIZE
        } else {
            LEGACY_PAGE_SIZE
        }
    }
    /// A 64-bit image hashes with SHA-256. A 32-bit one runs on iOS 10 at
    /// most, and from iOS 5 on, so it hashes with SHA-1, which all of them read.
    fn hash(self) -> HashAlg {
        if self.bits64 {
            HashAlg::Sha256
        } else {
            HashAlg::Sha1
        }
    }
}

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
    /// Exact bytes of the enclosing bundle's Info.plist and CodeResources.
    pub info_plist: Option<&'a [u8]>,
    pub resources: Option<&'a [u8]>,
}

impl Signing<'_> {
    fn page_size_for(&self, layout: Layout) -> u32 {
        if self.page_size == 0 {
            layout.page_size()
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
    let probe = build_signature(bytes, signing, image.layout)?;
    image.set_signature(bytes, code_limit, probe.len())?;
    let signature = build_signature(bytes, signing, image.layout)?;
    if signature.len() != probe.len() {
        return Err(Error::msg("signature length is not stable across passes"));
    }
    bytes.extend_from_slice(&signature);
    Ok(())
}

/// The architectures a Mach-O file holds, by Apple's names: every slice of a
/// universal file, or the one a thin image is built for.
pub fn fat_arch_names(bytes: &[u8]) -> Vec<String> {
    fn name(cpu: u32, sub: u32) -> Option<&'static str> {
        match (cpu, sub & 0x00ff_ffff) {
            (12, 6) => Some("armv6"),
            (12, 9) => Some("armv7"),
            (12, 10) => Some("armv7f"),
            (12, 11) => Some("armv7s"),
            (12, 12) => Some("armv7k"),
            (0x0100_000c, 2) => Some("arm64e"),
            (0x0100_000c, _) => Some("arm64"),
            (0x0200_000c, _) => Some("arm64_32"),
            (7, _) => Some("i386"),
            (0x0100_0007, _) => Some("x86_64"),
            _ => None,
        }
    }
    let word = |at: usize, big: bool| {
        bytes.get(at..at + 4).map(|b| {
            let b: [u8; 4] = b.try_into().unwrap();
            if big {
                u32::from_be_bytes(b)
            } else {
                u32::from_le_bytes(b)
            }
        })
    };
    let mut out = Vec::new();
    match word(0, true) {
        // fat_header, then fat_arch entries of 20 bytes (fat_arch_64: 32).
        Some(magic @ (0xcafe_babe | 0xcafe_babf)) => {
            let stride = if magic == 0xcafe_babe { 20 } else { 32 };
            let count = word(4, true).unwrap_or(0) as usize;
            for i in 0..count.min(64) {
                let at = 8 + i * stride;
                if let (Some(cpu), Some(sub)) = (word(at, true), word(at + 4, true)) {
                    out.extend(name(cpu, sub).map(str::to_owned));
                }
            }
        }
        _ => {
            if let (Some(0xfeed_face | 0xfeed_facf), Some(cpu), Some(sub)) =
                (word(0, false), word(4, false), word(8, false))
            {
                out.extend(name(cpu, sub).map(str::to_owned));
            }
        }
    }
    out
}

/// True when `bytes` starts with a Mach-O image this module can sign.
pub fn is_macho(bytes: &[u8]) -> bool {
    MachO::parse(bytes).is_ok()
}

/// True when the image carries a code signature; `None` when it is not a Mach-O.
pub fn check_signed(bytes: &[u8]) -> Option<bool> {
    if matches!(u32le(bytes, 0)?, MH_MAGIC_64 | MH_MAGIC) {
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

/// A parsed thin little-endian Mach-O header, 64-bit or 32-bit.
pub struct MachO {
    layout: Layout,
    ncmds: usize,
    sizeofcmds: usize,
    signature_cmd: Option<usize>,
    linkedit_cmd: Option<usize>,
}

impl MachO {
    pub fn parse(bytes: &[u8]) -> Result<MachO> {
        let bad = || Error::msg("not a thin little-endian Mach-O image");
        let layout = match u32le(bytes, 0).ok_or_else(bad)? {
            MH_MAGIC_64 => Layout { bits64: true },
            MH_MAGIC => Layout { bits64: false },
            _ => return Err(bad()),
        };
        let ncmds = u32le(bytes, 16).ok_or_else(bad)? as usize;
        let sizeofcmds = u32le(bytes, 20).ok_or_else(bad)? as usize;
        let mut image = MachO {
            layout,
            ncmds,
            sizeofcmds,
            signature_cmd: None,
            linkedit_cmd: None,
        };
        let mut off = layout.header();
        for _ in 0..ncmds {
            let cmd = u32le(bytes, off).ok_or_else(bad)?;
            let size = u32le(bytes, off + 4).ok_or_else(bad)? as usize;
            if size < 8 || off + size > bytes.len() {
                return Err(bad());
            }
            if cmd == LC_CODE_SIGNATURE {
                image.signature_cmd = Some(off);
            } else if cmd == layout.segment_cmd()
                && segment_name(bytes, off).as_deref() == Some("__LINKEDIT")
            {
                image.linkedit_cmd = Some(off);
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
    /// Add the command in existing header padding, preserving the file's
    /// segment offsets, virtual addresses and section contents.
    fn add_signature_command(&self, bytes: &mut [u8]) -> Result<()> {
        if self.signature_cmd.is_some() {
            return Ok(());
        }
        let layout = self.layout;
        let at = layout.header() + self.sizeofcmds;
        if at > bytes.len() {
            return Err(Error::msg(
                "Mach-O load commands run past the end of the file",
            ));
        }
        // File offsets and virtual addresses must retain their alignment and
        // relationship. Use the linker's header padding; inserting 16 bytes
        // here corrupts every segment after __TEXT and its PC-relative code.
        let mut first_section = bytes.len();
        let mut off = layout.header();
        for _ in 0..self.ncmds {
            let cmd = u32le(bytes, off).unwrap_or_default();
            let size = u32le(bytes, off + 4).unwrap_or_default() as usize;
            if size < 8 {
                break;
            }
            if cmd == layout.segment_cmd() {
                for i in 0..layout.nsects(bytes, off) {
                    let section = off + layout.segment_size() + i * layout.section_size();
                    let start = layout.section_offset(bytes, section);
                    if start > 0 {
                        first_section = first_section.min(start);
                    }
                }
            }
            off += size;
        }
        if at + SIGNATURE_CMD_SIZE > first_section
            || bytes
                .get(at..at + SIGNATURE_CMD_SIZE)
                .is_none_or(|padding| padding.iter().any(|b| *b != 0))
        {
            return Err(Error::msg("insufficient Mach-O header padding for LC_CODE_SIGNATURE; link with -headerpad,0x1000"));
        }
        put_u32(bytes, 16, (self.ncmds + 1) as u32);
        put_u32(bytes, 20, (self.sizeofcmds + SIGNATURE_CMD_SIZE) as u32);
        put_u32(bytes, at, LC_CODE_SIGNATURE);
        put_u32(bytes, at + 4, SIGNATURE_CMD_SIZE as u32);
        Ok(())
    }

    /// Point the signature command at the new signature, and grow `__LINKEDIT`
    /// to cover it: the kernel maps the segment, and the loader validates that
    /// the signature lies inside it.
    fn set_signature(&self, bytes: &mut [u8], dataoff: usize, len: usize) -> Result<()> {
        let layout = self.layout;
        let cmd = self
            .signature_cmd
            .unwrap_or(layout.header() + self.sizeofcmds);
        put_u32(bytes, cmd + 8, dataoff as u32);
        put_u32(bytes, cmd + 12, len as u32);
        if let Some(seg) = self.linkedit_cmd {
            let fileoff = layout.fileoff(bytes, seg) as usize;
            let end = dataoff + len;
            if end > fileoff {
                layout.put_wide(bytes, seg + 48, seg + 36, (end - fileoff) as u64);
                let size = layout
                    .vmsize(bytes, seg)
                    .max(align(end - fileoff, layout.page_size() as usize) as u64);
                layout.put_wide(bytes, seg + 32, seg + 28, size);
            }
        }
        Ok(())
    }
}

fn segment_name(bytes: &[u8], at: usize) -> Option<String> {
    let name = bytes.get(at + 8..at + 24)?;
    let end = name.iter().position(|b| *b == 0).unwrap_or(name.len());
    Some(String::from_utf8_lossy(&name[..end]).into_owned())
}

/// Assemble the embedded signature: the code directory, the entitlements and,
/// for a real identity, a CMS signature over the code directory.
fn build_signature(code: &[u8], signing: &Signing, layout: Layout) -> Result<Vec<u8>> {
    let entitlements = signing.entitlements.map(|e| blob(CSMAGIC_ENTITLEMENTS, e));
    // DER entitlements arrived with iOS 15, which no 32-bit device runs.
    let der_entitlements = signing
        .entitlements
        .filter(|_| layout.bits64)
        .map(|xml| {
            let value = crate::plistx::decode(xml)?;
            Ok::<_, Error>(blob(CSMAGIC_DER_ENTITLEMENTS, &der_plist(&value)?))
        })
        .transpose()?;
    let mut special = vec![(2, blob(0xfade_0c01, &0u32.to_be_bytes()))];
    if let Some(ent) = &entitlements {
        special.push((SPECIAL_ENTITLEMENTS, ent.clone()));
    }
    if let Some(ent) = &der_entitlements {
        special.push((7, ent.clone()));
    }
    if let Some(info) = signing.info_plist {
        special.push((1, info.to_vec()));
    }
    if let Some(resources) = signing.resources {
        special.push((3, resources.to_vec()));
    }
    let alg = layout.hash();
    let directory = code_directory_blob(code, signing, layout, &special);
    let mut parts = vec![(SLOT_CODEDIRECTORY, directory.clone())];
    parts.push((2, special[0].1.clone()));
    if let Some(ent) = &entitlements {
        parts.push((SLOT_ENTITLEMENTS, ent.clone()));
    }
    if let Some(ent) = der_entitlements {
        parts.push((SLOT_DER_ENTITLEMENTS, ent));
    }
    if let Some((der, key_pem)) = signing.identity {
        parts.push((
            SLOT_CMS,
            blob(CSMAGIC_BLOBWRAPPER, &cms(&directory, alg, der, key_pem)?),
        ));
    }
    Ok(super_blob(&parts))
}

fn code_directory_blob(
    code: &[u8],
    signing: &Signing,
    layout: Layout,
    special: &[(usize, Vec<u8>)],
) -> Vec<u8> {
    let alg = layout.hash();
    // Seven special slots name the DER entitlements; an image without them
    // carries the five slots its era's code directory had.
    let special_slots = if layout.bits64 {
        CD_SPECIAL_SLOTS
    } else {
        SPECIAL_ENTITLEMENTS
    };
    let ident = signing.identifier.as_bytes();
    let team = signing.team_id.unwrap_or_default().as_bytes();
    let ident_offset = align(CD_HEADER, 16);
    let after_ident = align(ident_offset + ident.len() + 1, 16);
    let team_offset = (!team.is_empty()).then_some(after_ident);
    let after_team = team_offset.map_or(after_ident, |at| align(at + team.len() + 1, 16));
    let hash_size = alg.size();
    let hash_offset = align(after_team + special_slots * hash_size, 16);

    let limit = code.len();
    let page_size = signing.page_size_for(layout) as usize;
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
    put_be_u32(&mut out, 24, special_slots as u32);
    put_be_u32(&mut out, 28, pages as u32);
    put_be_u32(&mut out, 32, limit as u32);
    out[36] = hash_size as u8;
    out[37] = alg.id();
    out[38] = 0; // platform: not a platform binary
    out[39] = signing.page_size_for(layout).trailing_zeros() as u8;
    put_be_u32(&mut out, 48, team_offset.unwrap_or(0) as u32);
    put_be_u64(&mut out, 56, limit as u64);
    // The executable segment is the file-backed __TEXT region.
    if let Ok(image) = MachO::parse(code) {
        let mut at = layout.header();
        for _ in 0..image.ncmds {
            if u32le(code, at) == Some(layout.segment_cmd())
                && segment_name(code, at).as_deref() == Some("__TEXT")
            {
                put_be_u64(&mut out, 64, layout.fileoff(code, at));
                put_be_u64(&mut out, 72, layout.filesize(code, at));
            }
            at += u32le(code, at + 4).unwrap_or(0) as usize;
        }
    }
    if u32le(code, 12) == Some(2) {
        put_be_u64(&mut out, 80, 1);
    }
    out[ident_offset..ident_offset + ident.len()].copy_from_slice(ident);
    if let Some(at) = team_offset {
        out[at..at + team.len()].copy_from_slice(team);
    }

    // Special slots run backwards from the page hashes: slot -k lives at
    // hash_offset - k*hash_size.
    for (slot, bytes) in special {
        let at = hash_offset - slot * hash_size;
        out[at..at + hash_size].copy_from_slice(&alg.hash(bytes));
    }
    for page in 0..pages {
        let from = (page * page_size).min(limit);
        let to = ((page + 1) * page_size).min(limit);
        let at = hash_offset + page * hash_size;
        out[at..at + hash_size].copy_from_slice(&alg.hash(&code[from..to]));
    }
    out
}

/// A detached CMS signature over the code directory. A SHA-256 directory is
/// bound by Apple's hash-agility attributes; a SHA-1 one, for a 32-bit image,
/// is signed with a SHA-1 digest and names its cdhash, the form the iOS
/// releases those devices run verify. The content type stays pkcs7-data.
fn cms(directory: &[u8], alg: HashAlg, cert_der: &[u8], key_pem: &str) -> Result<Vec<u8>> {
    use plist::Value;
    let cert = X509::from_der(cert_der)?;
    let key = PKey::private_key_from_pem(key_pem.as_bytes())?;
    if !cert.public_key()?.public_eq(&key) {
        return Err(Error::msg("signing certificate and key do not match"));
    }
    if key.id() != openssl::pkey::Id::RSA {
        return Err(Error::msg("code signing requires an RSA identity"));
    }
    const DATA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x01];
    const SIGNED: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x02];
    const SHA256: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01];
    const SHA1: &[u8] = &[0x2b, 0x0e, 0x03, 0x02, 0x1a];
    let digest = alg.hash(directory);
    let (oid, message_digest) = match alg {
        HashAlg::Sha256 => (SHA256, MessageDigest::sha256()),
        HashAlg::Sha1 => (SHA1, MessageDigest::sha1()),
    };
    let hashes = crate::plistx::encode_xml(&crate::plistx::dict_with(|d| {
        d.insert(
            "cdhashes".into(),
            Value::Array(vec![Value::Data(digest[..20].to_vec())]),
        );
    }))?;
    let attribute = |oid: &[u8], value: Vec<u8>| der_sequence(&[der(0x06, oid), der(0x31, &value)]);
    let mut attrs = vec![
        attribute(
            &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x09, 0x03],
            der(0x06, DATA),
        ),
        attribute(
            &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x09, 0x04],
            der(0x04, &digest),
        ),
        attribute(
            &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x63, 0x64, 0x09, 0x01],
            der(0x04, &hashes),
        ),
    ];
    // The second agility attribute names a SHA-256 directory; iOS 11 brought
    // it, and a SHA-1 signature is for the releases before.
    if alg == HashAlg::Sha256 {
        let agility = [der_sequence(&[der(0x06, SHA256), der(0x04, &digest)])];
        attrs.push(attribute(
            &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x63, 0x64, 0x09, 0x02],
            agility.concat(),
        ));
    }
    attrs.sort();
    let mut signer = Signer::new(message_digest, &key)?;
    signer.update(&der(0x31, &attrs.concat()))?;
    let signature = signer.sign_to_vec()?;
    let algorithm = der_sequence(&[der(0x06, oid), der(0x05, &[])]);
    let mut serial = cert.serial_number().to_bn()?.to_vec();
    if serial.first().is_none_or(|b| b & 0x80 != 0) {
        serial.insert(0, 0);
    }
    let issuer_serial = der_sequence(&[cert.issuer_name().to_der()?, der(0x02, &serial)]);
    let signer_info = der_sequence(&[
        der(0x02, &[1]),
        issuer_serial,
        algorithm.clone(),
        der(0xa0, &attrs.concat()),
        der_sequence(&[
            der(
                0x06,
                &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01],
            ),
            der(0x05, &[]),
        ]),
        der(0x04, &signature),
    ]);
    let mut certs = vec![cert_der.to_vec()];
    let wwdr = X509::from_der(include_bytes!("../assets/apple/apple-wwdr-g3.der"))?;
    let wwdr_key = wwdr.public_key()?;
    if cert.issuer_name().to_der()? == wwdr.subject_name().to_der()? && cert.verify(&wwdr_key)? {
        certs.push(wwdr.to_der()?);
    }
    certs.sort();
    let signed_data = der_sequence(&[
        der(0x02, &[1]),
        der(0x31, &algorithm),
        der_sequence(&[der(0x06, DATA)]),
        der(0xa0, &certs.concat()),
        der(0x31, &signer_info),
    ]);
    Ok(der_sequence(&[der(0x06, SIGNED), der(0xa0, &signed_data)]))
}

fn der(tag: u8, bytes: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    if bytes.len() < 128 {
        out.push(bytes.len() as u8);
    } else {
        let length = bytes.len().to_be_bytes();
        let start = length.iter().position(|b| *b != 0).unwrap();
        out.push(0x80 | (length.len() - start) as u8);
        out.extend_from_slice(&length[start..]);
    }
    out.extend_from_slice(bytes);
    out
}

fn der_sequence(values: &[Vec<u8>]) -> Vec<u8> {
    der(0x30, &values.concat())
}

fn der_plist(value: &plist::Value) -> Result<Vec<u8>> {
    use plist::Value;
    Ok(match value {
        Value::Boolean(v) => der(0x01, &[u8::from(*v)]),
        Value::String(v) => der(0x0c, v.as_bytes()),
        Value::Data(v) => der(0x04, v),
        Value::Integer(v) => {
            let bytes = v
                .as_signed()
                .map(i64::to_be_bytes)
                .unwrap_or_else(|| v.as_unsigned().unwrap().to_be_bytes());
            let mut start = 0;
            while start < 7
                && ((bytes[start] == 0 && bytes[start + 1] & 0x80 == 0)
                    || (bytes[start] == 0xff && bytes[start + 1] & 0x80 != 0))
            {
                start += 1;
            }
            let mut integer = bytes[start..].to_vec();
            if v.as_signed().is_none() && integer[0] & 0x80 != 0 {
                integer.insert(0, 0);
            }
            der(0x02, &integer)
        }
        Value::Array(v) => der_sequence(&v.iter().map(der_plist).collect::<Result<Vec<_>>>()?),
        Value::Dictionary(v) => {
            let mut entries = v
                .iter()
                .map(|(k, v)| Ok(der_sequence(&[der(0x0c, k.as_bytes()), der_plist(v)?])))
                .collect::<Result<Vec<_>>>()?;
            entries.sort();
            der(0x31, &entries.concat())
        }
        _ => return Err(Error::msg("unsupported entitlement value for DER encoding")),
    })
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum HashAlg {
    Sha1,
    Sha256,
}

impl HashAlg {
    /// `CS_HASHTYPE_SHA1` is 1, `CS_HASHTYPE_SHA256` 2.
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
