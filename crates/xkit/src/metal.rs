//! The Metal archive `metallib` links, from measured bytes, and the
//! frontends that answer for the Metal toolchain.
//!
//! Xcode compiles each `.metal` source to an AIR module — LLVM bitcode for
//! the AIR target, produced by Apple's clang — and links the modules into
//! the app bundle's `.metallib` with `metallib`, the library
//! `makeDefaultLibrary` reads. The archive is measured from Apple's own
//! metallibs: a 0x58-byte header naming every region, a table of records
//! per shader (NAME, TYPE, HASH, OFFT, VERS, MDSZ, RFLT) where an entry
//! ends at ENDT carrying the next entry's size, the last entry's and the
//! table's own end are the bare tag, and RLST and UUID records between
//! them name the pool's place and the archive's id — the
//! code and reflect tables of one record per shader, the modules tiling
//! the data region at their OFFT offsets — each one behind a 20-byte
//! header, its record carried to a 16-byte boundary by MDSZ — and the
//! serialized name pool the file ends with. The header's last field is
//! the data region's size, not an offset: in both measured files it is
//! the module records' sum. The Icon Composer's `default.metallib` (14
//! shaders) and the CoreImage one (60 entries) answer every number here.
//!
//! `metallib` is carried: it links AIR modules into the archive, and a
//! parsed archive rebuilds byte for byte. An entry is named for a kernel
//! inside its module — the names [`crate::air::module_names`] reads from
//! the module's value symbol table, one entry per kernel, the module's
//! bytes repeated; a module that names no kernel is named by its file's
//! stem. `metal` is carried too: [`crate::airc`] compiles a Metal subset
//! to the AIR modules, so a build that names a `.metal` source compiles,
//! and a construct outside the subset fails naming itself and its file —
//! the wall stands at the construct, not behind the tool.
//!
//! Two facts stay OPEN and disclosed: the hash Apple records over a module
//! (sha256 of the module's bytes stands in), and the pool's full
//! serialization (the names and the ENDT end are written; the packed
//! offset table is not). The fat, per-GPU-family form a macOS SDK
//! metallib carries is not produced: what is written is the single-slice,
//! code-less archive the measured app-side files are.

use std::path::PathBuf;

use sha2::{Digest, Sha256};

use crate::{Error, Result};

/// The compiler's own version.
pub const METAL_VERSION: &str = "metal version xtool-1.0\n";

/// The archiver's own version.
pub const METALLIB_VERSION: &str = "metallib version xtool-1.0\n";

/// The archive's magic, at 0x0.
pub const MTLB_MAGIC: &[u8; 4] = b"MTLB";
/// The archive's version, at 0x4.
pub const MTLB_VERSION: u32 = 0x28001;
/// The archive's flags, at 0x8.
pub const MTLB_FLAGS: u32 = 0x81000007;
/// The header's size, and the shader table's offset.
pub const HEADER_SIZE: usize = 0x58;
/// The table's end records: RLST's pool offset and size, UUID's 16 bytes.
/// Both measured archives carry exactly these two, so a table is its
/// entries' bytes, these, and the bare tag that ends it.
pub const TOC_RECORDS_LEN: usize = 2 * (6 + 16);
/// A module's header magic — LLVM's block-end marker — at the data
/// offset's start, then zero, the header's size, the module's size, and
/// the parent's end.
pub const MODULE_HEADER_MAGIC: u32 = 0x0b17_c0de;
/// A module header's size.
pub const MODULE_HEADER_SIZE: usize = 20;
/// The boundary a module record carries itself to: the 20-byte header,
/// the module, and the zero padding that fills the record out.
pub const RECORD_ALIGN: usize = 16;
/// An empty code or reflect table's record: the record's size 8, the tag
/// ENDT. An app-side archive compiles no machine code, so every one of
/// its records is this filler.
pub const TABLE_RECORD: &[u8; 8] = &[8, 0, 0, 0, b'E', b'N', b'D', b'T'];
/// An AIR module's magic: LLVM's bitstream.
pub const AIR_MAGIC: &[u8; 4] = b"BC\xc0\xde";

/// One shader's entry: the table's records and the module's bytes.
#[derive(Debug, Clone)]
pub struct Shader {
    /// The NAME record: the shader's name.
    pub name: String,
    /// The TYPE record: 4 in the measured shader archives, 2 in the
    /// CoreImage kernel's.
    pub kind: u8,
    /// The HASH record: 32 bytes naming the module's bytes.
    pub hash: Vec<u8>,
    /// The OFFT record: the code offset, the code size, and the module's
    /// offset into the data region.
    pub offt: [u64; 3],
    /// The VERS record: the AIR ABI, (2, 6, 3, 1) across the measured files.
    pub vers: [u16; 4],
    /// The RFLT record: the reflect data's size. The data itself stands
    /// in no measured archive.
    pub reflect: u64,
    /// The MDSZ record: the module's record size — the header, the
    /// module, and the padding that carries the record to
    /// [`RECORD_ALIGN`].
    pub mdsz: u64,
    /// The module: LLVM bitcode for the AIR target.
    pub air: Vec<u8>,
}

/// The archive: the table's entries, the code and reflect tables, and the
/// serialized name pool the file ends with.
#[derive(Debug, Clone)]
pub struct Archive {
    /// The table's entries, in the table's order.
    pub shaders: Vec<Shader>,
    /// The code table's bytes: one record per shader, filled where the
    /// archive carries compiled machine code.
    pub code: Vec<u8>,
    /// The reflect table's bytes.
    pub refl: Vec<u8>,
    /// The table's end records, between the last entry's end and the
    /// table's own: RLST names the pool's offset and size, UUID carries
    /// the archive's id.
    pub toc_tail: Vec<u8>,
    /// The pool's bytes, from its offset to the file's end.
    pub tail: Vec<u8>,
}

fn u16_at(b: &[u8], at: usize) -> usize {
    usize::from(u16::from_le_bytes([b[at], b[at + 1]]))
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().expect("four bytes"))
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().expect("eight bytes"))
}

fn trim_nul(text: &[u8]) -> &[u8] {
    match text.last() {
        Some(0) => &text[..text.len() - 1],
        _ => text,
    }
}

/// Read an archive: the header's regions, the table's records, the
/// modules, and the pool.
pub fn parse(bytes: &[u8]) -> Result<Archive> {
    let bad = |why: &str| Error::msg(format!("not an Apple metallib: {why}"));
    if bytes.len() < HEADER_SIZE + 8 || &bytes[..4] != MTLB_MAGIC {
        return Err(bad("magic"));
    }
    if u32_at(bytes, 4) != MTLB_VERSION {
        return Err(bad("the archive's version"));
    }
    let field = |at: usize| -> usize { u64_at(bytes, at) as usize };
    let toc_end = field(0x28);
    let refl_off = field(0x38);
    let data_off = field(0x48);
    let count = u32_at(bytes, 0x58) as usize;
    if data_off > bytes.len() || refl_off > data_off || toc_end > refl_off {
        return Err(bad("the header's regions"));
    }
    // The table: records of tag, size, payload from 0x60. Each entry ends
    // at ENDT, whose payload is two bytes whatever its size field says —
    // the field names the next entry's size. The last entry's ENDT is the
    // table's own end: the bare tag.
    let mut shaders: Vec<Shader> = Vec::new();
    let mut entry: Option<Shader> = None;
    let mut pos = HEADER_SIZE + 8;
    // Where the table's end records start: after the last entry's bare tag.
    let mut records_at = None;
    while pos + 4 <= toc_end {
        let tag = &bytes[pos..pos + 4];
        if tag == b"ENDT" {
            // The table's own end is the bare tag at the table's end. An
            // entry that has a next ends at the eight-byte record naming
            // that entry's size; the last entry ends at the bare tag.
            if pos + 4 == toc_end {
                break;
            }
            if let Some(shader) = entry.take() {
                shaders.push(shader);
            }
            if bytes.get(pos + 8..pos + 12) == Some(b"NAME") {
                pos += 8;
            } else {
                records_at = Some(pos + 4);
                pos += 4;
            }
            continue;
        }
        let len = u16_at(bytes, pos + 4);
        let payload = bytes
            .get(pos + 6..pos + 6 + len)
            .ok_or_else(|| bad("a record past the end"))?;
        match tag {
            b"NAME" => {
                entry = Some(Shader {
                    name: String::from_utf8_lossy(trim_nul(payload)).into_owned(),
                    kind: 0,
                    hash: Vec::new(),
                    offt: [0; 3],
                    vers: [0; 4],
                    reflect: 0,
                    mdsz: 0,
                    air: Vec::new(),
                });
            }
            b"TYPE" => {
                if let Some(shader) = &mut entry {
                    shader.kind = payload.first().copied().unwrap_or(0);
                }
            }
            b"HASH" => {
                if let Some(shader) = &mut entry {
                    shader.hash = payload.to_vec();
                }
            }
            b"OFFT" => {
                if let Some(shader) = &mut entry {
                    if payload.len() >= 24 {
                        for i in 0..3 {
                            shader.offt[i] = u64::from_le_bytes(
                                payload[i * 8..i * 8 + 8].try_into().expect("eight bytes"),
                            );
                        }
                    }
                }
            }
            b"VERS" => {
                if let Some(shader) = &mut entry {
                    if payload.len() >= 8 {
                        for i in 0..4 {
                            shader.vers[i] =
                                u16::from_le_bytes([payload[i * 2], payload[i * 2 + 1]]);
                        }
                    }
                }
            }
            b"MDSZ" => {
                if let Some(shader) = &mut entry {
                    shader.mdsz = u64_at(payload, 0);
                }
            }
            b"RFLT" => {
                if let Some(shader) = &mut entry {
                    shader.reflect = u64_at(payload, 0);
                }
            }
            _ => {}
        }
        pos += 6 + len;
    }
    if shaders.len() != count {
        return Err(bad("the table's count"));
    }
    // The table's end records ride between the last entry's bare tag and
    // the table's own.
    let records_at = records_at.ok_or_else(|| bad("the table's end records"))?;
    let toc_tail = bytes
        .get(records_at..toc_end - 4)
        .ok_or_else(|| bad("the table's end records"))?
        .to_vec();
    // The modules tile the data region at the offsets the table names:
    // each behind its 20-byte header, its record carried to RECORD_ALIGN
    // by MDSZ. The last record's end is the pool's start.
    let mut end = data_off;
    for shader in &mut shaders {
        let at = data_off + shader.offt[2] as usize;
        if at != end || at + MODULE_HEADER_SIZE > bytes.len() {
            return Err(bad("a module header off the region's tile"));
        }
        let size = u32_at(bytes, at + 12) as usize;
        let record = record_size(size);
        if shader.mdsz as usize != record {
            return Err(bad("the record size"));
        }
        if at + record > bytes.len() {
            return Err(bad("a module past the end"));
        }
        shader.air = bytes[at + MODULE_HEADER_SIZE..at + MODULE_HEADER_SIZE + size].to_vec();
        end = at + record;
    }
    Ok(Archive {
        shaders,
        code: bytes[toc_end..refl_off].to_vec(),
        refl: bytes[refl_off..data_off].to_vec(),
        toc_tail,
        tail: bytes[end..].to_vec(),
    })
}

/// A module record's size: the header and the module, carried to the
/// record's 16-byte boundary.
fn record_size(air_len: usize) -> usize {
    (MODULE_HEADER_SIZE + air_len).div_ceil(RECORD_ALIGN) * RECORD_ALIGN
}

/// An entry's bytes: NAME, TYPE, HASH, OFFT, VERS, MDSZ, RFLT, and ENDT's
/// own eight. The last entry's end is the bare four-byte tag, which the
/// table's size counts once, in its own place.
fn entry_len(s: &Shader) -> usize {
    6 + s.name.len() + 1 + 7 + 38 + 30 + 14 + 14 + 14 + 8
}

/// Write one record: the tag, the payload's size, the payload — with the
/// NUL a text record's measured payload carries.
fn record(out: &mut Vec<u8>, tag: &[u8; 4], payload: &[u8], nul: bool) {
    let len = payload.len() + usize::from(nul);
    out.extend_from_slice(tag);
    out.extend_from_slice(&(len as u16).to_le_bytes());
    out.extend_from_slice(payload);
    if nul {
        out.push(0);
    }
}

/// Tile the archive: the header naming every region, the table, the
/// tables' records, the modules behind their headers, the pool. A parsed
/// archive rebuilds byte for byte.
pub fn build(archive: &Archive) -> Vec<u8> {
    let n = archive.shaders.len();
    // The table: the count and the first entry's size, every entry, the
    // last entry's bare tag — the eight bytes entry_len counts for it —,
    // the table's end records, and the bare tag that ends the table.
    let toc_len = 8 + archive.shaders.iter().map(entry_len).sum::<usize>() + archive.toc_tail.len();
    // The header's third field is the entries' own size: the table less
    // its eight-byte head and its end records.
    let entries_len = toc_len - 8 - archive.toc_tail.len();
    let toc_end = HEADER_SIZE + toc_len;
    let refl_off = toc_end + archive.code.len();
    let data_off = refl_off + archive.refl.len();
    let data_len: usize = archive
        .shaders
        .iter()
        .map(|s| record_size(s.air.len()))
        .sum();
    // The header's last field is the data region's size, as the measured
    // files carry it; the pool runs from the region's end to the file's.
    let file_size = data_off + data_len + archive.tail.len();

    let mut out = Vec::with_capacity(file_size);
    out.extend_from_slice(MTLB_MAGIC);
    out.extend_from_slice(&MTLB_VERSION.to_le_bytes());
    out.extend_from_slice(&MTLB_FLAGS.to_le_bytes());
    out.extend_from_slice(&(n as u32).to_le_bytes());
    for value in [
        file_size as u64,
        HEADER_SIZE as u64,
        entries_len as u64,
        toc_end as u64,
        archive.code.len() as u64,
        refl_off as u64,
        archive.refl.len() as u64,
        data_off as u64,
        data_len as u64,
    ] {
        out.extend_from_slice(&value.to_le_bytes());
    }
    out.extend_from_slice(&(n as u32).to_le_bytes());
    out.extend_from_slice(&(entry_len(&archive.shaders[0]) as u32).to_le_bytes());
    for (index, shader) in archive.shaders.iter().enumerate() {
        record(&mut out, b"NAME", shader.name.as_bytes(), true);
        record(&mut out, b"TYPE", &[shader.kind], false);
        record(&mut out, b"HASH", &shader.hash, false);
        let mut offt = Vec::new();
        for value in shader.offt {
            offt.extend_from_slice(&value.to_le_bytes());
        }
        record(&mut out, b"OFFT", &offt, false);
        let mut vers = Vec::new();
        for value in shader.vers {
            vers.extend_from_slice(&value.to_le_bytes());
        }
        record(&mut out, b"VERS", &vers, false);
        let size = record_size(shader.air.len()) as u64;
        record(&mut out, b"MDSZ", &size.to_le_bytes(), false);
        record(&mut out, b"RFLT", &shader.reflect.to_le_bytes(), false);
        // An entry with a next ends at ENDT naming that entry's size.
        if index + 1 < n {
            let next = entry_len(&archive.shaders[index + 1]) as u16;
            out.extend_from_slice(b"ENDT");
            out.extend_from_slice(&next.to_le_bytes());
            out.extend_from_slice(&[0, 0]);
        }
    }
    // The last entry's end, the table's end records, the table's own end.
    out.extend_from_slice(b"ENDT");
    out.extend_from_slice(&archive.toc_tail);
    out.extend_from_slice(b"ENDT");
    out.extend_from_slice(&archive.code);
    out.extend_from_slice(&archive.refl);
    for shader in &archive.shaders {
        out.extend_from_slice(&MODULE_HEADER_MAGIC.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(MODULE_HEADER_SIZE as u32).to_le_bytes());
        out.extend_from_slice(&(shader.air.len() as u32).to_le_bytes());
        out.extend_from_slice(&0xffff_ffffu32.to_le_bytes());
        out.extend_from_slice(&shader.air);
        // The record's end is its boundary: the padding carries it there.
        let pad = record_size(shader.air.len()) - MODULE_HEADER_SIZE - shader.air.len();
        out.resize(out.len() + pad, 0);
    }
    out.extend_from_slice(&archive.tail);
    out
}

/// Link AIR modules into an archive, the `metallib`'s own job. Apple's
/// hash over a module is OPEN: sha256 of the module's bytes stands in.
/// The code and reflect tables carry one 8-byte ENDT record per module,
/// as the measured app-side archive — which compiles no machine code —
/// measures them.
pub fn link(shaders: &[(&str, &[u8])]) -> Vec<u8> {
    let mut list: Vec<Shader> = Vec::new();
    for (name, air) in shaders {
        let kind = crate::air::module_entries(air)
            .ok()
            .and_then(|entries| entries.into_iter().find(|(n, _)| n == name))
            .map(|(_, kind)| kind)
            .unwrap_or(4);
        list.push(Shader {
            name: (*name).to_owned(),
            kind,
            hash: Sha256::digest(air).to_vec(),
            offt: [0, 0, 0],
            vers: [2, 6, 3, 1],
            reflect: 0,
            mdsz: record_size(air.len()) as u64,
            air: air.to_vec(),
        });
    }
    // The measured OFFT: the code record's 8-byte step by the entry's
    // place, and the module's cumulative offset in the data region,
    // stepped by the records' padded sizes.
    let mut meta = 0u64;
    for (index, shader) in list.iter_mut().enumerate() {
        shader.offt = [8 * index as u64, 8 * index as u64, meta];
        meta += shader.mdsz;
    }
    let code = TABLE_RECORD.repeat(list.len());
    let refl = TABLE_RECORD.repeat(list.len());
    let tail = synthesize_pool(&list);
    // The table's end records name the pool's place, which the table's
    // size decides: the records are the fixed TOC_RECORDS_LEN bytes.
    let toc_len = 8 + list.iter().map(entry_len).sum::<usize>() + TOC_RECORDS_LEN;
    let pool_off = HEADER_SIZE
        + toc_len
        + code.len()
        + refl.len()
        + list.iter().map(|s| record_size(s.air.len())).sum::<usize>();
    let toc_tail = toc_records(pool_off as u64, tail.len() as u64, &archive_id(&list));
    build(&Archive {
        shaders: list,
        code,
        refl,
        toc_tail,
        tail,
    })
}

/// The name pool, as a measured archive's end is shaped: the entries'
/// names, NUL-ended, and the file's own ENDT. Apple's packed offset table
/// is OPEN; this pool carries the names.
fn synthesize_pool(shaders: &[Shader]) -> Vec<u8> {
    let mut out = Vec::new();
    for shader in shaders {
        out.extend_from_slice(shader.name.as_bytes());
        out.push(0);
    }
    out.extend_from_slice(b"ENDT");
    out
}

/// The table's end records: RLST names the pool's offset and size, UUID
/// carries the archive's id. Exactly these two, as both measured archives.
fn toc_records(pool_off: u64, pool_len: u64, uuid: &[u8; 16]) -> Vec<u8> {
    let mut pool = Vec::new();
    pool.extend_from_slice(&pool_off.to_le_bytes());
    pool.extend_from_slice(&pool_len.to_le_bytes());
    let mut out = Vec::new();
    record(&mut out, b"RLST", &pool, false);
    record(&mut out, b"UUID", uuid, false);
    out
}

/// The archive's id. Apple's own is OPEN — how it is chosen is not
/// measured here: this one is the module names' digest, so one link of
/// one set of names is one id.
fn archive_id(shaders: &[Shader]) -> [u8; 16] {
    let mut digest = Sha256::new();
    for shader in shaders {
        digest.update(shader.name.as_bytes());
        digest.update([0]);
    }
    let sum = digest.finalize();
    let mut id = [0u8; 16];
    id.copy_from_slice(&sum[..16]);
    id
}

/// The argument after `flag`, as the tool was given it.
fn value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.iter()
        .position(|arg| arg == flag)
        .and_then(|index| args.get(index + 1))
        .map(String::as_str)
}

/// Answer the Metal compiler's command line: `metal [-c] <source.metal>
/// -o <out.air>`, with the flags Xcode passes. [`crate::airc`] compiles
/// the source's Metal subset to an AIR module, written to `-o` (the
/// source's stem with `.air` where the flag is absent). A construct
/// outside the subset fails naming itself and its file.
pub fn run(args: &[String]) -> Result<()> {
    if args
        .iter()
        .any(|arg| arg == "--version" || arg == "-version")
    {
        print!("{METAL_VERSION}");
        return Ok(());
    }
    let source = args.iter().find(|arg| arg.ends_with(".metal"));
    let Some(source) = source else {
        return Err(Error::msg(
            "metal: usage: metal [-c] <source.metal> -o <output.air>",
        ));
    };
    let text = std::fs::read_to_string(source)
        .map_err(|e| Error::msg(format!("cannot read {source}: {e}")))?;
    let module =
        crate::airc::compile_with(&text, source, &include_dirs(args), value(args, "-target"))?;
    let out = value(args, "-o")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(source).with_extension("air"));
    std::fs::write(&out, crate::air::write(&module))
        .map_err(|e| Error::msg(format!("cannot write {}: {e}", out.display())))?;
    Ok(())
}

/// The include search paths, as the Metal driver names them: `-I dir`
/// and `-I<dir>`, in order.
fn include_dirs(args: &[String]) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut next = false;
    for arg in args {
        if next {
            dirs.push(PathBuf::from(arg));
            next = false;
        } else if arg == "-I" {
            next = true;
        } else if let Some(rest) = arg.strip_prefix("-I") {
            dirs.push(PathBuf::from(rest));
        }
    }
    // The SDK's own headers (`TargetConditionals.h` among them) answer
    // angle includes through the `-isysroot` sysroot's include tree.
    if let Some(sysroot) = value(args, "-isysroot") {
        dirs.push(PathBuf::from(sysroot).join("usr/include"));
    }
    dirs
}

/// Answer `metallib`'s command line: the AIR modules named by the build,
/// linked into the output archive. An entry carries the name of a kernel
/// inside its module — the names [`crate::air::module_names`] reads from
/// the module's value symbol table, one entry per kernel over the module's
/// bytes; a module that names no kernel is named by its file's stem.
pub fn run_link(args: &[String]) -> Result<()> {
    if args
        .iter()
        .any(|arg| arg == "--version" || arg == "-version")
    {
        print!("{METALLIB_VERSION}");
        return Ok(());
    }
    let out = value(args, "-o")
        .ok_or_else(|| Error::msg("metallib: usage: metallib <in.air>... -o <out.metallib>"))?;
    let mut list: Vec<(String, Vec<u8>)> = Vec::new();
    for input in args.iter().filter(|arg| arg.ends_with(".air")) {
        let path = PathBuf::from(input);
        let air =
            std::fs::read(&path).map_err(|e| Error::msg(format!("cannot read {input}: {e}")))?;
        if !air.starts_with(AIR_MAGIC) {
            return Err(Error::msg(format!("{input} is not an AIR module")));
        }
        match crate::air::module_names(&air)
            .ok()
            .filter(|names| !names.is_empty())
        {
            Some(names) => {
                for name in names {
                    list.push((name, air.clone()));
                }
            }
            None => {
                let name = path
                    .file_stem()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned();
                list.push((name, air));
            }
        }
    }
    if list.is_empty() {
        return Err(Error::msg("metallib: no AIR modules to link"));
    }
    let pairs: Vec<(&str, &[u8])> = list
        .iter()
        .map(|(name, air)| (name.as_str(), air.as_slice()))
        .collect();
    std::fs::write(out, link(&pairs))
        .map_err(|e| Error::msg(format!("cannot write {out}: {e}")))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Apple's own archive, on the host that carries the SDK.
    fn apple_archive() -> Option<Vec<u8>> {
        let home = std::env::var("XTOOL_APPLE_XCODE")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("/Applications/Xcode.app"));
        std::fs::read(home.join(
            "Contents/Applications/Icon Composer.app/Contents/Frameworks/\
             IconRendering.framework/Versions/A/Resources/default.metallib",
        ))
        .ok()
    }

    #[test]
    fn an_apple_archive_parses_to_its_measured_facts() {
        let Some(bytes) = apple_archive() else {
            return;
        };
        let archive = parse(&bytes).expect("the archive parses");
        assert_eq!(archive.shaders.len(), 14);
        assert_eq!(archive.shaders[0].name, "glassHighlight");
        assert_eq!(archive.shaders[0].kind, 4);
        assert_eq!(archive.shaders[0].vers, [2, 6, 3, 1]);
        assert_eq!(archive.shaders[0].hash.len(), 32);
        // The measured OFFT: entry 1 rides the data region's fifth
        // kilobyte of modules, behind an 8-byte code record.
        assert_eq!(archive.shaders[1].offt, [8, 8, 0x2250]);
        // A module is its record's size less the 20-byte header and the
        // padding to the record's boundary, and it is LLVM's magic.
        assert_eq!(archive.shaders[0].air.len(), 0x2230);
        assert_eq!(archive.shaders[0].mdsz, 0x2250);
        assert!(archive.shaders[0].air.starts_with(AIR_MAGIC));
        assert!(archive.tail.ends_with(b"ENDT"));
        // The table's end records: RLST names the pool the file ends with,
        // and UUID carries the archive's id.
        assert_eq!(archive.toc_tail.len(), TOC_RECORDS_LEN);
        assert_eq!(&archive.toc_tail[..4], b"RLST");
        let pool_off = u64_at(&bytes, 0x48) + u64_at(&bytes, 0x50);
        assert_eq!(u64_at(&archive.toc_tail, 6), pool_off);
        assert_eq!(u64_at(&archive.toc_tail, 14), bytes.len() as u64 - pool_off);
        // RLST's record is 22 bytes; UUID follows and the table's records end.
        assert_eq!(&archive.toc_tail[22..26], b"UUID");
    }

    #[test]
    fn an_apple_archive_rebuilds_byte_for_byte() {
        let Some(bytes) = apple_archive() else {
            return;
        };
        let archive = parse(&bytes).expect("the archive parses");
        assert_eq!(
            build(&archive),
            bytes,
            "the archive rebuilds from its parsed parts"
        );
    }

    #[test]
    fn linker_preserves_vertex_and_fragment_stage_types() {
        let source = include_str!("../tests/fixtures/Viewer.metal");
        let module =
            crate::airc::compile_with(source, "Viewer.metal", &[], Some("air64-apple-ios17.0"))
                .unwrap();
        assert_eq!(module.triple, "air64_v26-apple-ios17.0");
        let air = crate::air::write(&module);
        assert_eq!(
            crate::air::module_entries(&air).unwrap(),
            vec![("nd_vertex".into(), 0), ("nd_fragment".into(), 1)]
        );
        let archive = parse(&link(&[("nd_vertex", &air), ("nd_fragment", &air)])).unwrap();
        assert_eq!(
            archive.shaders.iter().map(|s| s.kind).collect::<Vec<_>>(),
            [0, 1]
        );
    }

    #[test]
    fn modules_link_into_an_archive_that_reads_back() {
        let air0 = [AIR_MAGIC as &[u8], b"\x35\x14\x00\x00"].concat();
        let air1 = [AIR_MAGIC as &[u8], b"\x35\x14\x00\x01"].concat();
        let bytes = link(&[("nd_vertex", &air0), ("nd_fragment", &air1)]);
        let archive = parse(&bytes).expect("the link reads back");
        assert_eq!(archive.shaders.len(), 2);
        assert_eq!(archive.shaders[0].name, "nd_vertex");
        assert_eq!(archive.shaders[1].air, air1);
        // The record's boundary steps the data region: two 8-byte
        // modules ride 16-byte records.
        assert_eq!(archive.shaders[1].offt, [8, 8, 2 * RECORD_ALIGN as u64]);
        // The pool's place, named by the RLST record the link synthesized.
        let pool_off = u64_at(&bytes, 0x48) + u64_at(&bytes, 0x50);
        assert_eq!(u64_at(&archive.toc_tail, 6), pool_off);
        assert_eq!(u64_at(&archive.toc_tail, 14), bytes.len() as u64 - pool_off);
        assert_eq!(build(&archive), bytes, "and rebuilds byte for byte");
    }

    /// The test directory, unique to this process.
    fn work_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("xtool-metal-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("the test dir");
        dir
    }

    const FILL: &str = "using namespace metal;
         kernel void fillKernel(device float4 *out [[buffer(0)]],
                                uint2 gid [[thread_position_in_grid]]) {
             out[gid.x] = float4(1.0, 0.5, 0.25, 1.0);
         }";

    #[test]
    fn metal_compiles_a_source_to_an_air_module() {
        let dir = work_dir();
        let source = dir.join("Fill.metal");
        std::fs::write(&source, FILL).expect("the source writes");
        let air = dir.join("Fill.air");
        run(&[
            "-c".to_owned(),
            source.display().to_string(),
            "-o".to_owned(),
            air.display().to_string(),
        ])
        .expect("the source compiles");
        let bytes = std::fs::read(&air).expect("the module is written");
        assert!(bytes.starts_with(AIR_MAGIC));
        assert_eq!(
            crate::air::module_names(&bytes).expect("the module reads"),
            ["fillKernel"]
        );
    }

    #[test]
    fn a_quoted_include_joins_the_source_the_driver_would_read_it_from() {
        let dir = work_dir();
        std::fs::write(dir.join("S.h"), "struct S { float4 v; };\n").expect("the header writes");
        std::fs::write(
            dir.join("Inc.metal"),
            "#include <metal_stdlib>\n#include \"S.h\"\n\
             kernel void incKernel(device S *a [[buffer(0)]], device S *b [[buffer(1)]]) {\n    a[0] = b[0];\n}",
        )
        .expect("the source writes");
        let air = dir.join("Inc.air");
        run(&[
            "-c".to_owned(),
            dir.join("Inc.metal").display().to_string(),
            "-o".to_owned(),
            air.display().to_string(),
            "-I".to_owned(),
            dir.display().to_string(),
        ])
        .expect("the include is inlined and the kernel compiles");
        let bytes = std::fs::read(&air).expect("the module is written");
        assert_eq!(
            crate::air::module_names(&bytes).expect("the module reads"),
            ["incKernel"]
        );
    }

    #[test]
    fn an_include_nothing_answers_names_the_header() {
        let dir = work_dir();
        std::fs::write(
            dir.join("Lost.metal"),
            "#include \"Missing.h\"\nkernel void lostKernel(device float *o [[buffer(0)]]) { *o = 1.0; }",
        )
        .expect("the source writes");
        let error = run(&[
            "-c".to_owned(),
            dir.join("Lost.metal").display().to_string(),
            "-o".to_owned(),
            dir.join("Lost.air").display().to_string(),
            "-I".to_owned(),
            dir.join("headers").display().to_string(),
        ])
        .unwrap_err()
        .to_string();
        assert!(error.contains("Missing.h"), "{error}");
    }

    #[test]
    fn a_construct_outside_the_subset_names_itself_and_its_file() {
        let dir = work_dir();
        let source = dir.join("Switch.metal");
        std::fs::write(
            &source,
            "kernel void pickKernel(device int *o [[buffer(0)]]) {
                 switch (*o) { case 0: break; default: break; }
             }",
        )
        .expect("the source writes");
        let error = run(&[
            "-c".to_owned(),
            source.display().to_string(),
            "-o".to_owned(),
            dir.join("Switch.air").display().to_string(),
        ])
        .unwrap_err()
        .to_string();
        assert!(error.contains("Switch.metal"), "{error}");
        assert!(error.contains("switch"), "{error}");
    }

    #[test]
    fn the_link_names_entries_for_the_kernels_inside_the_modules() {
        let dir = work_dir();
        let module = crate::airc::compile(FILL, "Fill.metal").expect("the kernel compiles");
        // The module's name is this test's own: the dir is the process's,
        // and a sibling test's `metal` run writes `Fill.air` there.
        std::fs::write(dir.join("Link.air"), crate::air::write(&module))
            .expect("the module writes");
        // A module that carries no names is named by its file's stem.
        std::fs::write(
            dir.join("raw.air"),
            [AIR_MAGIC as &[u8], b"\x35\x14\x00\x00"].concat(),
        )
        .expect("the raw module writes");
        let archive = dir.join("default.metallib");
        run_link(&[
            dir.join("Link.air").display().to_string(),
            dir.join("raw.air").display().to_string(),
            "-o".to_owned(),
            archive.display().to_string(),
        ])
        .expect("the link runs");
        let bytes = std::fs::read(&archive).expect("the archive is written");
        let archive = parse(&bytes).expect("the archive reads back");
        assert_eq!(archive.shaders.len(), 2);
        assert_eq!(archive.shaders[0].name, "fillKernel");
        assert_eq!(archive.shaders[1].name, "raw");
        assert!(archive.shaders[0].air.starts_with(AIR_MAGIC));
    }

    #[test]
    fn the_frontends_answer_their_version_probes() {
        run(&["--version".to_owned()]).expect("metal answers");
        run_link(&["--version".to_owned()]).expect("metallib answers");
    }
}
