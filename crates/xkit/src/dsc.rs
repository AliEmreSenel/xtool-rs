//! The dyld shared cache, read natively.
//!
//! iOS 17+ splits the cache into a metadata base file and numbered parts,
//! each part carrying its own header (measured on iOS 27.0, iPhone 13):
//!
//! - every file starts with a `dyld_v1` header: `u32@0x10` is the offset of
//!   its mapping table, `u32@0x14` the number of 32-byte
//!   `{address, size, fileoff, maxprot, initprot}` entries. A mapping's
//!   `fileoff` is an absolute offset inside its own file (its header page
//!   is the start of the mapped region), so an address maps to
//!   `(file, fileoff + address - mapping.address)`.
//! - the base file (no numeric suffix) carries the image table: `u32@0x88`
//!   is its offset, `u32@0x90` the count, entries 32 bytes
//!   `{u64, u64, u64 address, u32 modtime, u32 pathoff}` with the path a
//!   NUL-terminated string in the base file at `pathoff`.
//! - a download carries several caches (iOS under the cryptex path, a
//!   small DriverKit one under `System`), each cache's parts siblings in
//!   its own directory. Their address spaces overlap — measured: every
//!   DriverKit mapping sits inside an iOS part's span — so they are never
//!   merged: the OS cache is the set whose base file names the most
//!   images. Within one cache the mappings measured do not overlap, and
//!   the region rule below is the defensive form of that.
//! - an address's region is the most specific mapping, the one starting
//!   latest at or before it, not simply the last by address.
//!
//! An image's Mach-O sits at its `address`. Segment `fileoff`s are
//! file-based (the region base is `mapping.address - mapping.fileoff` of
//! the mapping whose file range holds them), and so are every command's
//! file-offset fields — all of them resolve through the mapping that
//! holds `__LINKEDIT`, one shared region every image's file offsets point
//! into (measured: all images share one string table there). Exploding an
//! image therefore repacks it like this:
//!
//! - segments are sliced per-image: the cache packs many images into one
//!   region, so a segment runs to the next image's first segment in that
//!   region; segments in shared runtime regions (e.g. `__OBJC_RO`, which
//!   no image owns) come out empty.
//! - `__LINKEDIT` is replaced by a packed slice of just the ranges the
//!   commands reference (symtab, dysymtab arrays, chained fixups, export
//!   trie, function starts…), and the symbol strings referenced by the
//!   nlist entries are rebuilt into a fresh table at the end of the file.
//!   The code signature is dropped. Every command offset is remapped
//!   through the packed slice; sizes and counts stay as they are.
//! - the rebuilt file stands alone: `MH_DYLIB_IN_CACHE` is cleared (LLDB
//!   rebases every `fileoff` off the text address while that bit is set,
//!   and then rejects the file), and section file offsets ride their
//!   segment's slice.
//!
//! The `.map` companion is not cache data and is skipped; `.symbols` is
//! kept so its mapping resolves in the address table.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::{Error, Result as XResult};

const MAGIC: &[u8; 7] = b"dyld_v1";
const PREFIX: &str = "dyld_shared_cache_arm64e";
const MAPPING_OFF: usize = 0x10;
const MAPPING_COUNT: usize = 0x14;
const MAPPING_SIZE: usize = 32;
const IMAGES_OFF: usize = 0x88;
const IMAGES_COUNT: usize = 0x90;
const IMAGE_ENTRY_SIZE: usize = 32;

const MH_MAGIC_64: u32 = 0xfeed_facf;
const MH_DYLIB_IN_CACHE: u32 = 0x8000_0000;
const LC_SYMTAB: u32 = 0x02;
const LC_DYSYMTAB: u32 = 0x04;
const LC_SEGMENT_64: u32 = 0x19;
const LC_CODE_SIGNATURE: u32 = 0x1d;
const LC_DYLD_INFO: u32 = 0x22;
const LC_DYLD_INFO_ONLY: u32 = 0x8000_0022;
const LC_FUNCTION_STARTS: u32 = 0x26;
const LC_DATA_IN_CODE: u32 = 0x29;
const LC_DYLIB_CODE_SIGN_DRS: u32 = 0x2b;
const LC_DYLD_EXPORTS_TRIE: u32 = 0x8000_0033;
const LC_DYLD_CHAINED_FIXUPS: u32 = 0x8000_0034;
const DEFAULT_ALIGN: u32 = 14;
const LINKEDIT_ALIGN: u64 = 0x1000;
const STRING_CAP: usize = 512;

struct Mapping {
    address: u64,
    size: u64,
    fileoff: u64,
    part: usize,
}

/// One dylib the cache holds.
#[derive(Debug, Clone)]
pub struct Image {
    /// The device path it loads from, e.g. `/usr/lib/libobjc.A.dylib`.
    pub path: String,
    /// The cache address its Mach-O header lives at.
    pub address: u64,
}

/// An opened cache: the files it is spread over, the address table that
/// maps any address to one of them, and the image list (sorted by address).
pub struct Cache {
    parts: Vec<PathBuf>,
    mappings: Vec<Mapping>,
    images: Vec<Image>,
}

/// One `LC_SEGMENT_64` of an image: its command offset plus the fields
/// the rebuild reads and patches.
struct Segment {
    ca: usize,
    name: String,
    vmaddr: u64,
    filesize: u64,
}

fn u32_at(buf: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        buf.get(off..off + 4)?.try_into().unwrap(),
    ))
}

fn u64_at(buf: &[u8], off: usize) -> Option<u64> {
    Some(u64::from_le_bytes(
        buf.get(off..off + 8)?.try_into().unwrap(),
    ))
}

fn put_u32(buf: &mut [u8], off: usize, value: u32) {
    buf[off..off + 4].copy_from_slice(&value.to_le_bytes());
}

fn put_u64(buf: &mut [u8], off: usize, value: u64) {
    buf[off..off + 8].copy_from_slice(&value.to_le_bytes());
}

fn align_up(value: u64, align: u64) -> u64 {
    (value + align - 1) & !(align - 1)
}

/// `dyld_shared_cache_arm64e`, its numbered parts, and the named sub-files
/// (`.NN.dylddata` and the `.symbols` string file): the cache's data lives
/// in all of them. `.map` is a companion, not cache data.
fn is_part_name(name: &str) -> bool {
    match name.strip_prefix(PREFIX) {
        None => false,
        Some("") => true,
        Some(suffix) => suffix.starts_with('.') && !suffix.starts_with(".map"),
    }
}

/// The parts of every cache under `dir`, recursively: the download keeps
/// the device's layout, so a cache sits in the cryptex directory the
/// symbols service names. `.map` companions are skipped.
pub fn parts(dir: &Path) -> XResult<Vec<PathBuf>> {
    let mut found = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(node) = stack.pop() {
        for entry in std::fs::read_dir(&node)? {
            let path = entry?.path();
            if path.is_dir() {
                stack.push(path);
            } else if path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(is_part_name)
            {
                found.push(path);
            }
        }
    }
    found.sort();
    if found.is_empty() {
        return Err(Error::msg(
            "the download has no dyld shared cache; run `xtool symbols pull`",
        ));
    }
    Ok(found)
}

/// The parts of the cache to read: the group under `dir` whose base file
/// names the most images. A download carries several caches — the iOS one
/// under the cryptex path, a small DriverKit one under `System` — and each
/// cache's parts are siblings in its own directory. Merging the sets would
/// mix two address spaces.
fn cache_parts(dir: &Path) -> XResult<Vec<PathBuf>> {
    // Group by directory, keeping parts' sorted order inside each group.
    let mut groups: Vec<(PathBuf, Vec<PathBuf>)> = Vec::new();
    for path in parts(dir)? {
        let parent = path.parent().unwrap_or(dir).to_path_buf();
        match groups.iter_mut().find(|(d, _)| *d == parent) {
            Some((_, group)) => group.push(path),
            None => groups.push((parent, vec![path])),
        }
    }
    let mut best: Option<(usize, Vec<PathBuf>)> = None;
    for (_, group) in groups {
        let Some(base) = group
            .iter()
            .find(|p| p.file_name().and_then(|n| n.to_str()) == Some(PREFIX))
        else {
            continue;
        };
        let mut head = vec![0u8; 0x400];
        File::open(base)?.read_exact(&mut head)?;
        let count = u32_at(&head, IMAGES_COUNT).unwrap_or(0) as usize;
        if best.as_ref().is_none_or(|(c, _)| count > *c) {
            best = Some((count, group));
        }
    }
    best.map(|(_, group)| group).ok_or_else(|| {
        Error::msg("the download has no dyld shared cache; run `xtool symbols pull`")
    })
}

/// The byte offset `off` in the packed slice for a file-based command
/// offset `value`, resolved through the linkedit mapping.
fn pack_pos(pack: &[(u64, u64, u64)], addr: u64) -> Option<u64> {
    let i = pack.partition_point(|(lo, _, _)| *lo <= addr);
    if i == 0 {
        return None;
    }
    let (lo, hi, off) = pack[i - 1];
    if addr < hi {
        Some(off + (addr - lo))
    } else {
        None
    }
}

/// Remap the `u32` field at `ca + f` (a file-based cache offset) to its
/// position in the packed slice; fields that reference nothing kept (the
/// size halves, offsets outside the slice) stay as they are.
fn remap_field(
    cmds: &mut [u8],
    ca: usize,
    f: usize,
    cmd_base: u64,
    pack: &[(u64, u64, u64)],
    le_new: u64,
) {
    let Some(v) = u32_at(cmds, ca + f) else {
        return;
    };
    if v == 0 {
        return;
    }
    if let Some(p) = pack_pos(pack, cmd_base + u64::from(v)) {
        put_u32(cmds, ca + f, (le_new + p) as u32);
    }
}

/// `(cmd, cmdsize)` for the load command at `off`, when one fits.
fn command_at(cmds: &[u8], off: usize) -> Option<(u32, usize)> {
    let cmd = u32_at(cmds, off)?;
    let size = u32_at(cmds, off + 4)? as usize;
    if size < 8 || off + size > cmds.len() {
        return None;
    }
    Some((cmd, size))
}

impl Cache {
    /// Open the cache whose parts live under `dir`: reads every part's
    /// mapping table and the base file's image list.
    pub fn open(dir: &Path) -> XResult<Cache> {
        let paths = cache_parts(dir)?;
        let mut parts = Vec::new();
        let mut mappings = Vec::new();
        let mut base: Option<Vec<u8>> = None;
        for (index, path) in paths.iter().enumerate() {
            let mut head = vec![0u8; 0x400];
            File::open(path)?.read_exact(&mut head)?;
            if !head.starts_with(MAGIC) {
                return Err(Error::msg(format!(
                    "{} is not a dyld shared cache",
                    path.display()
                )));
            }
            let mapping_off = u32_at(&head, MAPPING_OFF).unwrap_or(0) as usize;
            let mapping_count = u32_at(&head, MAPPING_COUNT).unwrap_or(0) as usize;
            if mapping_off + mapping_count * MAPPING_SIZE > head.len() {
                return Err(Error::msg(format!(
                    "{}'s mapping table is out of range",
                    path.display()
                )));
            }
            for i in 0..mapping_count {
                let e = mapping_off + i * MAPPING_SIZE;
                mappings.push(Mapping {
                    address: u64_at(&head, e).unwrap(),
                    size: u64_at(&head, e + 8).unwrap(),
                    fileoff: u64_at(&head, e + 16).unwrap(),
                    part: index,
                });
            }
            parts.push(path.clone());
            let suffix = path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_prefix(PREFIX))
                .unwrap_or("");
            if suffix.is_empty() {
                base = Some(std::fs::read(path)?);
            }
        }
        let base = base.ok_or_else(|| {
            Error::msg("the cache has no base file (the part named `dyld_shared_cache_arm64e`)")
        })?;
        let table = u32_at(&base, IMAGES_OFF).unwrap_or(0) as usize;
        let count = u32_at(&base, IMAGES_COUNT).unwrap_or(0) as usize;
        if table + count * IMAGE_ENTRY_SIZE > base.len() {
            return Err(Error::msg("the cache's image table is out of range"));
        }
        let mut images = Vec::with_capacity(count);
        for i in 0..count {
            let e = table + i * IMAGE_ENTRY_SIZE;
            let address = u64_at(&base, e + 16).unwrap();
            let path_off = u32_at(&base, e + 28).unwrap() as usize;
            let path = base
                .get(path_off..)
                .and_then(|rest| rest.split(|b| *b == 0).next())
                .and_then(|s| std::str::from_utf8(s).ok())
                .ok_or_else(|| Error::msg(format!("the cache's image #{i} has no readable path")))?
                .to_owned();
            images.push(Image { path, address });
        }
        images.sort_by_key(|i| i.address);
        mappings.sort_by_key(|m| m.address);
        Ok(Cache {
            parts,
            mappings,
            images,
        })
    }

    /// The dylibs the cache holds, sorted by cache address.
    pub fn images(&self) -> &[Image] {
        &self.images
    }

    /// The mapping whose address range holds `address`. Ranges can
    /// overlap, so the region is the *most specific* one — the mapping
    /// that starts latest at or before `address`: the search walks the
    /// mappings that start early enough and takes the first (latest) that
    /// covers.
    fn region(&self, address: u64) -> Option<&Mapping> {
        let upto = self.mappings.partition_point(|m| m.address <= address);
        self.mappings[..upto]
            .iter()
            .rev()
            .find(|m| m.size > 0 && address < m.address + m.size)
    }

    /// Read `len` bytes at a cache address, spanning parts when the range
    /// crosses a boundary.
    fn read(&self, files: &mut HashMap<usize, File>, address: u64, len: usize) -> XResult<Vec<u8>> {
        let mut out = Vec::with_capacity(len);
        let mut at = address;
        let end = address
            .checked_add(len as u64)
            .ok_or_else(|| Error::msg("cache read range overflows"))?;
        while at < end {
            if self.region(at).is_none() {
                // A gap between regions: the cache backs these bytes with
                // nothing, so a slice crossing one is zero-filled to the
                // next region and the read continues.
                let i = self.mappings.partition_point(|m| m.address <= at);
                let next = self.mappings.get(i).map_or(end, |m| m.address.min(end));
                out.resize(out.len() + (next - at) as usize, 0);
                at = next;
                continue;
            }
            let m = self.region(at).expect("gap handled above");
            let take = (m.address + m.size).min(end) - at;
            if let std::collections::hash_map::Entry::Vacant(e) = files.entry(m.part) {
                e.insert(File::open(&self.parts[m.part])?);
            }
            let file = files.get_mut(&m.part).expect("part is open");
            file.seek(SeekFrom::Start(m.fileoff + (at - m.address)))?;
            let mut chunk = vec![0u8; take as usize];
            file.read_exact(&mut chunk)?;
            out.extend_from_slice(&chunk);
            at += take;
        }
        Ok(out)
    }

    /// Read up to `cap` bytes at `address`, clamped to the containing
    /// region; unmapped addresses (the gaps between regions) read empty.
    fn read_bounded(&self, files: &mut HashMap<usize, File>, address: u64, cap: usize) -> Vec<u8> {
        let Some(m) = self.region(address) else {
            return Vec::new();
        };
        let len = ((m.address + m.size - address) as usize).min(cap);
        self.read(files, address, len).unwrap_or_default()
    }

    /// The vmaddrs of `address`'s segments, for slicing neighbours.
    fn segment_vms(&self, files: &mut HashMap<usize, File>, address: u64) -> XResult<Vec<u64>> {
        let head = self.read(files, address, 32)?;
        let ncmds = u32_at(&head, 16).unwrap_or(0) as usize;
        let sizeofcmds = u32_at(&head, 20).unwrap_or(0) as usize;
        let cmds = self.read(files, address + 32, sizeofcmds)?;
        let mut vms = Vec::new();
        let mut at = 0usize;
        for _ in 0..ncmds {
            let Some((cmd, size)) = command_at(&cmds, at) else {
                break;
            };
            if cmd == LC_SEGMENT_64 {
                if let Some(vmaddr) = u64_at(&cmds, at + 24) {
                    vms.push(vmaddr);
                }
            }
            at += size;
        }
        Ok(vms)
    }

    /// Rebuild one image as a standalone Mach-O under `out` at its device
    /// path, and report the file written. See the module docs for the
    /// layout the rebuild produces.
    pub fn extract(
        &self,
        files: &mut HashMap<usize, File>,
        image: &Image,
        out: &Path,
    ) -> XResult<PathBuf> {
        let mut head = self.read(files, image.address, 32)?;
        if u32::from_le_bytes(head[..4].try_into().unwrap()) != MH_MAGIC_64 {
            return Err(Error::msg(format!("{} is not a 64-bit Mach-O", image.path)));
        }
        // MH_DYLIB_IN_CACHE marks an un-exploded cache member: while the
        // bit is set LLDB rebases every segment's fileoff off the text
        // address and discards the file's own layout. A standalone file
        // must not carry it.
        let flags = u32_at(&head, 24).unwrap() & !MH_DYLIB_IN_CACHE;
        put_u32(&mut head, 24, flags);
        let ncmds = u32_at(&head, 16).unwrap() as usize;
        let sizeofcmds = u32_at(&head, 20).unwrap() as usize;
        let mut cmds = self.read(files, image.address + 32, sizeofcmds)?;

        // Segments in load order, plus every command's (offset, cmd).
        let mut segs: Vec<Segment> = Vec::new();
        let mut commands: Vec<(usize, u32)> = Vec::new();
        let mut at = 0usize;
        for _ in 0..ncmds {
            let Some((cmd, size)) = command_at(&cmds, at) else {
                break;
            };
            commands.push((at, cmd));
            if cmd == LC_SEGMENT_64 {
                let name = String::from_utf8_lossy(&cmds[at + 8..at + 24])
                    .trim_end_matches('\0')
                    .to_owned();
                segs.push(Segment {
                    ca: at,
                    name,
                    vmaddr: u64_at(&cmds, at + 24).unwrap(),
                    filesize: u64_at(&cmds, at + 48).unwrap(),
                });
            }
            at += size;
        }
        let le = segs
            .iter()
            .find(|s| s.name == "__LINKEDIT")
            .ok_or_else(|| Error::msg(format!("{} has no __LINKEDIT", image.path)))?;
        // Command offsets are file-based and resolve through the mapping
        // that holds __LINKEDIT: address = file offset + region - fileoff.
        let le_region = self.region(le.vmaddr).ok_or_else(|| {
            Error::msg(format!("{}'s __LINKEDIT is outside the cache", image.path))
        })?;
        let cmd_base = le_region.address - le_region.fileoff;

        // The ranges the commands reference, as cache addresses.
        let mut ranges: Vec<(u64, u64)> = Vec::new();
        for (ca, cmd) in &commands {
            match *cmd {
                LC_DYLD_INFO | LC_DYLD_INFO_ONLY => {
                    for f in [8usize, 16, 24, 32, 40] {
                        let off = u32_at(&cmds, ca + f).unwrap_or(0) as u64;
                        let size = u32_at(&cmds, ca + f + 4).unwrap_or(0) as u64;
                        if size > 0 {
                            ranges.push((cmd_base + off, size));
                        }
                    }
                }
                LC_SYMTAB => {
                    let symoff = u32_at(&cmds, ca + 8).unwrap_or(0) as u64;
                    let nsyms = u32_at(&cmds, ca + 12).unwrap_or(0) as u64;
                    if nsyms > 0 {
                        ranges.push((cmd_base + symoff, nsyms * 16));
                    }
                }
                LC_DYSYMTAB => {
                    for (f, esz) in [
                        (32usize, 12u64),
                        (40, 48),
                        (48, 16),
                        (56, 4),
                        (64, 8),
                        (72, 8),
                    ] {
                        let off = u32_at(&cmds, ca + f).unwrap_or(0) as u64;
                        let count = u32_at(&cmds, ca + f + 4).unwrap_or(0) as u64;
                        if count > 0 {
                            ranges.push((cmd_base + off, count * esz));
                        }
                    }
                }
                LC_FUNCTION_STARTS
                | LC_DATA_IN_CODE
                | LC_DYLIB_CODE_SIGN_DRS
                | LC_DYLD_EXPORTS_TRIE
                | LC_DYLD_CHAINED_FIXUPS => {
                    let off = u32_at(&cmds, ca + 8).unwrap_or(0) as u64;
                    let size = u32_at(&cmds, ca + 12).unwrap_or(0) as u64;
                    if size > 0 {
                        ranges.push((cmd_base + off, size));
                    }
                }
                _ => {}
            }
        }
        if ranges.is_empty() {
            return Err(Error::msg(format!(
                "{} references no linkedit data",
                image.path
            )));
        }

        // Merge them and pack the kept bytes into the slice.
        ranges.sort();
        let le_lo = le.vmaddr;
        let le_hi = le.vmaddr + le.filesize;
        let mut merged: Vec<(u64, u64)> = Vec::new();
        for (a, l) in ranges {
            let (a, b) = (a.max(le_lo), (a + l).min(le_hi));
            if a >= b {
                continue;
            }
            match merged.last_mut() {
                Some(last) if a <= last.1 => last.1 = b.max(last.1),
                _ => merged.push((a, b)),
            }
        }
        let mut pack: Vec<(u64, u64, u64)> = Vec::new(); // (lo, hi, slice offset)
        let mut slice_len = 0u64;
        for (a, b) in merged {
            pack.push((a, b, slice_len));
            slice_len += b - a;
        }
        let mut slice = vec![0u8; slice_len as usize];
        for (lo, hi, off) in &pack {
            // Ranges sit inside the linkedit mapping; a read failure (a
            // range crossing an unmapped gap) leaves zeros.
            if let Ok(bytes) = self.read(files, *lo, (*hi - *lo) as usize) {
                let o = *off as usize;
                slice[o..o + (hi - lo) as usize].copy_from_slice(&bytes);
            }
        }

        // Rebuild the symbol strings: every nlist and module name the
        // slice carries, collected, copied, and re-indexed.
        let symtab = commands
            .iter()
            .find(|(_, c)| *c == LC_SYMTAB)
            .map(|(ca, _)| *ca);
        let dysymtab = commands
            .iter()
            .find(|(_, c)| *c == LC_DYSYMTAB)
            .map(|(ca, _)| *ca);
        // Offset 0 names symbols whose n_strx is 0: an empty name hands
        // LLDB a null C-string, and its ConstString reads wild memory and
        // SIGSEGVs (seen in the ObjC trampoline), so index 0 is a byte.
        let mut blob: Vec<u8> = vec![b'n', 0];
        let mut strmap: HashMap<u32, u32> = HashMap::new();
        if let Some(ca) = symtab {
            let symoff = u32_at(&cmds, ca + 8).unwrap_or(0) as u64;
            let nsyms = u32_at(&cmds, ca + 12).unwrap_or(0) as u64;
            let stroff = cmd_base + u64::from(u32_at(&cmds, ca + 16).unwrap_or(0));
            let mut idxs: Vec<u32> = Vec::new();
            let mut rels: Vec<u64> = Vec::new();
            for i in 0..nsyms {
                if let Some(rel) = pack_pos(&pack, cmd_base + symoff + i * 16) {
                    rels.push(rel);
                    idxs.push(u32_at(&slice, rel as usize).unwrap_or(0));
                }
            }
            let mut modrels: Vec<u64> = Vec::new();
            if let Some(dca) = dysymtab {
                let modoff = u32_at(&cmds, dca + 40).unwrap_or(0) as u64;
                let nmod = u32_at(&cmds, dca + 44).unwrap_or(0) as u64;
                for i in 0..nmod {
                    if let Some(rel) = pack_pos(&pack, cmd_base + modoff + i * 48) {
                        modrels.push(rel);
                        idxs.push(u32_at(&slice, rel as usize).unwrap_or(0));
                    }
                }
            }
            idxs.sort_unstable();
            idxs.dedup();
            for si in idxs {
                strmap.insert(si, blob.len() as u32);
                let bytes = self.read_bounded(files, stroff + u64::from(si), STRING_CAP);
                let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
                blob.extend_from_slice(&bytes[..end]);
                blob.push(0);
            }
            for rel in rels.into_iter().chain(modrels) {
                let si = u32_at(&slice, rel as usize).unwrap_or(0);
                let n = strmap.get(&si).copied().unwrap_or(0);
                put_u32(&mut slice, rel as usize, n);
            }
        }

        // The next image in this image's region bounds its segment slices.
        let region = self.region(image.address);
        let mut nsegs: Vec<u64> = Vec::new();
        if let (Some(r), Some(i)) = (
            region,
            self.images
                .binary_search_by_key(&image.address, |x| x.address)
                .ok(),
        ) {
            if let Some(next) = self.images.get(i + 1) {
                if next.address < r.address + r.size {
                    nsegs = self.segment_vms(files, next.address).unwrap_or_default();
                }
            }
        }

        // Layout: header and commands at 0, per-image segment slices behind
        // them, the linkedit slice after that, strings last.
        let mut buf: Vec<u8> = Vec::new();
        buf.extend_from_slice(&head);
        buf.resize(32 + sizeofcmds, 0);
        let mut cur = (32 + sizeofcmds) as u64;
        for s in &segs {
            if s.name == "__LINKEDIT" {
                continue;
            }
            let align = 1u64 << DEFAULT_ALIGN;
            cur = align_up(cur, align);
            buf.resize(cur as usize, 0);
            let mut fs = 0u64;
            if s.filesize > 0 {
                if let Some(m) = self.region(s.vmaddr) {
                    let ends = nsegs
                        .iter()
                        .copied()
                        .filter(|v| {
                            *v > s.vmaddr
                                && self.region(*v).is_some_and(|nm| nm.address == m.address)
                        })
                        .min();
                    if let Some(end) = ends {
                        fs = end - s.vmaddr;
                    } else if region.is_some_and(|r| r.address == m.address) {
                        fs = (m.address + m.size) - s.vmaddr;
                    }
                }
            }
            put_u64(&mut cmds, s.ca + 40, cur);
            put_u64(&mut cmds, s.ca + 48, fs);
            // Sections ride their segment's slice.
            let nsects = u32_at(&cmds, s.ca + 64).unwrap_or(0);
            for i in 0..nsects as usize {
                let sec = s.ca + 72 + i * 80;
                let addr = u64_at(&cmds, sec + 32).unwrap_or(0);
                let off = u32_at(&cmds, sec + 48).unwrap_or(0);
                // Zero-filled sections own no file bytes (offset 0).
                if off > 0 && addr >= s.vmaddr && addr - s.vmaddr < fs {
                    put_u32(&mut cmds, sec + 48, (cur + (addr - s.vmaddr)) as u32);
                }
            }
            if fs > 0 {
                let data = self.read(files, s.vmaddr, fs as usize)?;
                buf.extend_from_slice(&data);
            }
            cur += fs;
        }
        let le_new = align_up(cur, LINKEDIT_ALIGN);
        buf.resize(le_new as usize, 0);
        put_u64(&mut cmds, le.ca + 40, le_new);
        put_u64(&mut cmds, le.ca + 48, slice_len);
        buf.extend_from_slice(&slice);
        cur = le_new + slice_len;

        // Patch every command offset through the packed slice.
        for (ca, cmd) in &commands {
            match *cmd {
                LC_DYLD_INFO | LC_DYLD_INFO_ONLY => {
                    // (offset, size) pairs: offsets ride the slice, sizes
                    // are byte counts, not addresses.
                    for f in [8usize, 16, 24, 32, 40] {
                        remap_field(&mut cmds, *ca, f, cmd_base, &pack, le_new);
                    }
                }
                LC_SYMTAB => remap_field(&mut cmds, *ca, 8, cmd_base, &pack, le_new),
                LC_DYSYMTAB => {
                    for f in [32usize, 40, 48, 56, 64, 72] {
                        remap_field(&mut cmds, *ca, f, cmd_base, &pack, le_new);
                    }
                }
                LC_FUNCTION_STARTS
                | LC_DATA_IN_CODE
                | LC_DYLIB_CODE_SIGN_DRS
                | LC_DYLD_EXPORTS_TRIE
                | LC_DYLD_CHAINED_FIXUPS => {
                    remap_field(&mut cmds, *ca, 8, cmd_base, &pack, le_new);
                }
                LC_CODE_SIGNATURE => {
                    put_u32(&mut cmds, *ca + 8, 0);
                    put_u32(&mut cmds, *ca + 12, 0);
                }
                _ => {}
            }
        }
        let str_new = align_up(cur, 16);
        buf.resize(str_new as usize, 0);
        buf.extend_from_slice(&blob);
        if let Some(ca) = symtab {
            put_u32(&mut cmds, ca + 16, str_new as u32);
            put_u32(&mut cmds, ca + 20, blob.len() as u32);
        }
        buf[32..32 + sizeofcmds].copy_from_slice(&cmds);

        let target = safe_join(out, &image.path)?;
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut file = File::create(&target)?;
        file.write_all(&buf)?;
        Ok(target)
    }
}

/// Join `path` (a device path like `/usr/lib/libobjc.A.dylib`) under
/// `root` without letting it escape.
fn safe_join(root: &Path, path: &str) -> XResult<PathBuf> {
    let mut out = root.to_path_buf();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                return Err(Error::msg(format!(
                    "the cache names a path outside the sysroot: {path}"
                )))
            }
            name => out.push(name),
        }
    }
    Ok(out)
}

/// Explode every image of the cache under `dir` into the sysroot at
/// `out`, and report how many landed. Images that cannot be rebuilt are
/// reported on stderr and skipped.
pub fn explode(dir: &Path, out: &Path) -> XResult<usize> {
    let cache = Cache::open(dir)?;
    let total = cache.images().len();
    let mut files: HashMap<usize, File> = HashMap::new();
    let mut done = 0usize;
    let mut skipped = 0usize;
    for image in cache.images() {
        // LLDB 21's Objective-C trampoline (AppleObjCTrampolineHandler →
        // ResolveReExportedSymbol) SIGSEGVs when libobjc.A.dylib loads
        // from disk (measured on the device). Omitting it keeps the
        // runtime on its memory path — its few frames print module-only
        // — and every other image keeps loading from disk with function
        // names.
        if image.path == "/usr/lib/libobjc.A.dylib" {
            skipped += 1;
            eprintln!(
                "sysroot: skipped {} (LLDB's ObjC trampoline crashes on it)",
                image.path
            );
            continue;
        }
        match cache.extract(&mut files, image, out) {
            Ok(_) => done += 1,
            Err(e) => {
                skipped += 1;
                eprintln!("sysroot: skipped {}: {e}", image.path);
            }
        }
        if done.is_multiple_of(500) {
            eprintln!("sysroot: {done} of {total} dylibs");
        }
    }
    if skipped > 0 {
        eprintln!("sysroot: {skipped} of {total} images skipped");
    }
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT_REGION: u64 = 0x180400000;
    const LE_REGION: u64 = 0x2d4ebc000;

    /// One `LC_SEGMENT_64`.
    fn segment(name: &str, vmaddr: u64, fileoff: u64, filesize: u64) -> Vec<u8> {
        let mut c = Vec::new();
        c.extend_from_slice(&LC_SEGMENT_64.to_le_bytes());
        c.extend_from_slice(&72u32.to_le_bytes());
        let mut segname = [0u8; 16];
        segname[..name.len()].copy_from_slice(name.as_bytes());
        c.extend_from_slice(&segname);
        c.extend_from_slice(&vmaddr.to_le_bytes());
        c.extend_from_slice(&0x1000u64.to_le_bytes()); // vmsize
        c.extend_from_slice(&fileoff.to_le_bytes());
        c.extend_from_slice(&filesize.to_le_bytes());
        c.extend_from_slice(&[0u8; 4]); // maxprot
        c.extend_from_slice(&[0u8; 4]); // initprot
        c.extend_from_slice(&0u32.to_le_bytes()); // nsects
        c.extend_from_slice(&14u32.to_le_bytes()); // flags (a bitmask; the rebuild ignores it)
        c
    }

    /// One `section_64`.
    fn section(addr: u64, size: u64, offset: u32) -> Vec<u8> {
        let mut s = Vec::new();
        s.extend_from_slice(&[0u8; 32]); // sectname, segname
        s.extend_from_slice(&addr.to_le_bytes());
        s.extend_from_slice(&size.to_le_bytes());
        s.extend_from_slice(&offset.to_le_bytes());
        s.extend_from_slice(&[0u8; 28]); // align, reloff, nreloc, flags, res1-3
        s
    }

    fn nlist(n_strx: u32) -> Vec<u8> {
        let mut n = Vec::new();
        n.extend_from_slice(&n_strx.to_le_bytes());
        n.extend_from_slice(&[0u8; 12]);
        n
    }

    /// Build a synthetic cache: a base file with two images, a data part
    /// whose mapping holds them, and a linkedit part holding the symtab,
    /// strings, function starts and code signature every image points at.
    /// Returns (text bytes of image 1, linkedit bytes).
    fn fixture(root: &Path) -> (Vec<u8>, Vec<u8>) {
        std::fs::create_dir_all(root).unwrap();

        // Image 1: __TEXT (fileoff 0, one section), __LINKEDIT, SYMTAB
        // (2 syms), FUNCTION_STARTS, CODE_SIGNATURE, DYLD_INFO.
        let mut le_cmds: Vec<u8> = Vec::new();
        let mut seg1 = segment("__TEXT", TEXT_REGION, 0, 0x1000);
        seg1[4..8].copy_from_slice(&152u32.to_le_bytes()); // cmdsize 72+80
        seg1[64..68].copy_from_slice(&1u32.to_le_bytes()); // nsects
        seg1.extend_from_slice(&section(TEXT_REGION + 0x100, 0x100, 0x9999));
        le_cmds.extend_from_slice(&seg1);
        le_cmds.extend_from_slice(&segment("__LINKEDIT", LE_REGION, 0x4000, 0x2000));
        le_cmds.extend_from_slice(&LC_SYMTAB.to_le_bytes());
        le_cmds.extend_from_slice(&24u32.to_le_bytes());
        le_cmds.extend_from_slice(&0x4100u32.to_le_bytes()); // symoff
        le_cmds.extend_from_slice(&2u32.to_le_bytes()); // nsyms
        le_cmds.extend_from_slice(&0x4200u32.to_le_bytes()); // stroff
        le_cmds.extend_from_slice(&8u32.to_le_bytes()); // strsize
        le_cmds.extend_from_slice(&LC_FUNCTION_STARTS.to_le_bytes());
        le_cmds.extend_from_slice(&16u32.to_le_bytes());
        le_cmds.extend_from_slice(&0x4400u32.to_le_bytes());
        le_cmds.extend_from_slice(&0x10u32.to_le_bytes());
        le_cmds.extend_from_slice(&LC_CODE_SIGNATURE.to_le_bytes());
        le_cmds.extend_from_slice(&16u32.to_le_bytes());
        le_cmds.extend_from_slice(&0x4410u32.to_le_bytes());
        le_cmds.extend_from_slice(&8u32.to_le_bytes());
        le_cmds.extend_from_slice(&LC_DYLD_INFO.to_le_bytes());
        le_cmds.extend_from_slice(&48u32.to_le_bytes());
        le_cmds.extend_from_slice(&0x4400u32.to_le_bytes()); // rebase off
        le_cmds.extend_from_slice(&0x10u32.to_le_bytes()); // rebase size
        le_cmds.extend_from_slice(&0u32.to_le_bytes()); // bind off
        le_cmds.extend_from_slice(&0x4405u32.to_le_bytes()); // bind size
        le_cmds.extend_from_slice(&0x4100u32.to_le_bytes()); // weak off
        le_cmds.extend_from_slice(&0x20u32.to_le_bytes()); // weak size
        le_cmds.extend_from_slice(&0u32.to_le_bytes()); // lazy off
        le_cmds.extend_from_slice(&0u32.to_le_bytes());
        le_cmds.extend_from_slice(&0u32.to_le_bytes()); // export off
        le_cmds.extend_from_slice(&0u32.to_le_bytes());
        let sizeof1 = le_cmds.len() as u32;
        let mut text = vec![0u8; 32];
        text[..4].copy_from_slice(&MH_MAGIC_64.to_le_bytes());
        text[16..20].copy_from_slice(&6u32.to_le_bytes()); // ncmds
        text[20..24].copy_from_slice(&sizeof1.to_le_bytes());
        text[24..28].copy_from_slice(&0x8210_0085u32.to_le_bytes()); // flags
        text.extend_from_slice(&le_cmds);
        text.resize(0x1000, 0x11); // __TEXT payload

        // Image 2: __TEXT at region+0x1000 (bounds image 1's slice),
        // __LINKEDIT, SYMTAB (1 sym at 0x4140).
        let mut cmds2: Vec<u8> = Vec::new();
        cmds2.extend_from_slice(&segment("__TEXT", TEXT_REGION + 0x1000, 0x1000, 0x1000));
        cmds2.extend_from_slice(&segment("__LINKEDIT", LE_REGION, 0x4000, 0x2000));
        cmds2.extend_from_slice(&LC_SYMTAB.to_le_bytes());
        cmds2.extend_from_slice(&24u32.to_le_bytes());
        cmds2.extend_from_slice(&0x4140u32.to_le_bytes());
        cmds2.extend_from_slice(&1u32.to_le_bytes());
        cmds2.extend_from_slice(&0x4200u32.to_le_bytes());
        cmds2.extend_from_slice(&8u32.to_le_bytes());
        let sizeof2 = cmds2.len() as u32;
        let mut text2 = vec![0u8; 32];
        text2[..4].copy_from_slice(&MH_MAGIC_64.to_le_bytes());
        text2[16..20].copy_from_slice(&3u32.to_le_bytes());
        text2[20..24].copy_from_slice(&sizeof2.to_le_bytes());
        text2.extend_from_slice(&cmds2);
        text2.resize(0x1000, 0x22);

        // Data part: header page, mapping {TEXT_REGION, 0x2000, 0x4000},
        // image bytes at 0x4000.
        let mut part = vec![0u8; 0x4000];
        part[..MAGIC.len()].copy_from_slice(MAGIC);
        part[0x10..0x14].copy_from_slice(&0x200u32.to_le_bytes());
        part[0x14..0x18].copy_from_slice(&1u32.to_le_bytes());
        part[0x200..0x208].copy_from_slice(&TEXT_REGION.to_le_bytes());
        part[0x208..0x210].copy_from_slice(&0x2000u64.to_le_bytes());
        part[0x210..0x218].copy_from_slice(&0x4000u64.to_le_bytes());
        part.extend_from_slice(&text);
        part.extend_from_slice(&text2);
        std::fs::write(root.join("dyld_shared_cache_arm64e.01"), &part).unwrap();

        // Linkedit part: mapping {LE_REGION, 0x2000, 0x4000}; nlists at
        // file 0x4100/0x4140, strings at 0x4200, starts at 0x4400, a
        // signature at 0x4410.
        let mut ledata = vec![0u8; 0x4000];
        ledata[..MAGIC.len()].copy_from_slice(MAGIC);
        ledata[0x10..0x14].copy_from_slice(&0x200u32.to_le_bytes());
        ledata[0x14..0x18].copy_from_slice(&1u32.to_le_bytes());
        ledata[0x200..0x208].copy_from_slice(&LE_REGION.to_le_bytes());
        ledata[0x208..0x210].copy_from_slice(&0x2000u64.to_le_bytes());
        ledata[0x210..0x218].copy_from_slice(&0x4000u64.to_le_bytes());
        // `le` is appended after ledata's 0x4000 bytes, so buffer offset N
        // is file offset 0x4000 + N.
        let mut le = vec![0u8; 0x100];
        le.extend_from_slice(&nlist(1)); // image 1 nlist @file 0x4100
        le.extend_from_slice(&nlist(4));
        le.resize(0x140, 0);
        le.extend_from_slice(&nlist(4)); // image 2 nlist @file 0x4140
        le.resize(0x200, 0);
        le.extend_from_slice(b"\0ab\0cd\0"); // strings @file 0x4200
        le.resize(0x400, 0);
        le.extend_from_slice(&[0x33u8; 0x10]); // function starts @file 0x4400
        le.extend_from_slice(b"SIGDATA!"); // code signature @file 0x4410
        le.resize(0x600, 0); // room past the slice end (file 0x4410)
        std::fs::write(
            root.join("dyld_shared_cache_arm64e.77.dyldlinkedit"),
            [ledata, le.clone()].concat(),
        )
        .unwrap();

        // Base file: two image entries, one zero-size mapping.
        let mut base = vec![0u8; 0x400];
        base[..MAGIC.len()].copy_from_slice(MAGIC);
        base[0x10..0x14].copy_from_slice(&0x80u32.to_le_bytes());
        base[0x14..0x18].copy_from_slice(&1u32.to_le_bytes()); // 1 mapping
        base[0x80..0x88].copy_from_slice(&TEXT_REGION.to_le_bytes());
        base[0x88..0x90].copy_from_slice(&0u64.to_le_bytes());
        base[0x90..0x98].copy_from_slice(&0u64.to_le_bytes());
        base[IMAGES_OFF..IMAGES_OFF + 4].copy_from_slice(&0x100u32.to_le_bytes());
        base[IMAGES_COUNT..IMAGES_COUNT + 4].copy_from_slice(&2u32.to_le_bytes());
        base[0x100 + 16..0x100 + 24].copy_from_slice(&TEXT_REGION.to_le_bytes());
        base[0x100 + 28..0x100 + 32].copy_from_slice(&0x200u32.to_le_bytes());
        base[0x120 + 16..0x120 + 24].copy_from_slice(&(TEXT_REGION + 0x1000).to_le_bytes());
        base[0x120 + 28..0x120 + 32].copy_from_slice(&0x240u32.to_le_bytes());
        let p1 = "/usr/lib/libfoo.dylib";
        base[0x200..0x200 + p1.len()].copy_from_slice(p1.as_bytes());
        let p2 = "/usr/lib/libbar.dylib";
        base[0x240..0x240 + p2.len()].copy_from_slice(p2.as_bytes());
        std::fs::write(root.join("dyld_shared_cache_arm64e"), &base).unwrap();
        // The mapping table is inside the 0x400 head; base has no mapping
        // table at 0x80 — the head read covers it.
        (text, le)
    }

    #[test]
    fn parts_skips_the_map_file() {
        let root = std::env::temp_dir().join(format!("xtool-dsc-parts-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        for name in [
            "dyld_shared_cache_arm64e",
            "dyld_shared_cache_arm64e.01",
            "dyld_shared_cache_arm64e.02.dylddata",
            "dyld_shared_cache_arm64e.map",
            "dyld_shared_cache_arm64e.symbols",
        ] {
            std::fs::write(root.join(name), b"x").unwrap();
        }
        let found = parts(&root).unwrap();
        assert_eq!(found.len(), 4);
        assert!(found
            .iter()
            .all(|p| !p.display().to_string().ends_with(".map")));
        assert!(found
            .iter()
            .any(|p| p.display().to_string().ends_with(".symbols")));
    }

    #[test]
    fn explode_rebuilds_images_with_packed_linkedit_and_strings() {
        let root = std::env::temp_dir().join(format!("xtool-dsc-explode-{}", std::process::id()));
        let (text, le) = fixture(&root);
        let out = root.join("sysroot");
        assert_eq!(explode(&root, &out).unwrap(), 2);

        // Image 1: __TEXT slice ends where image 2's __TEXT starts.
        let got = std::fs::read(out.join("usr/lib/libfoo.dylib")).unwrap();
        // The header comes out as it was, except the cache flag, cleared
        // so the file reads as a standalone Mach-O.
        assert_eq!(&got[..24], &text[..24]);
        assert_eq!(
            u32_at(&got, 24).unwrap(),
            0x0210_0085,
            "MH_DYLIB_IN_CACHE must clear"
        );
        assert_eq!(&got[28..32], &text[28..32]);
        let ca_text = 32;
        let ca_le = 32 + 152;
        let ca_sym = ca_le + 72;
        let ca_fs = ca_sym + 24;
        let ca_sig = ca_fs + 16;
        let ca_di = ca_sig + 16;
        // __TEXT packed at the first 16K boundary, sliced to image 2.
        let tf = u64_at(&got, ca_text + 40).unwrap();
        let ts = u64_at(&got, ca_text + 48).unwrap();
        assert_eq!(tf, 0x4000);
        assert_eq!(ts, 0x1000);
        assert_eq!(&got[tf as usize..(tf + ts) as usize], &text[..0x1000]);
        // The section rides its segment's slice.
        assert_eq!(u32_at(&got, ca_text + 72 + 48).unwrap(), 0x4100);
        // __LINKEDIT: one merged slice of file 0x4000..0x4410 (the bind
        // pair's (0, 0x4405) range, the symtab's nlists, the starts).
        let lef = u64_at(&got, ca_le + 40).unwrap();
        let les = u64_at(&got, ca_le + 48).unwrap();
        assert_eq!(lef, 0x5000);
        assert_eq!(les, 0x410);
        assert_eq!(&got[lef as usize..lef as usize + 0x20], &le[0..0x20]);
        // Command offsets remapped into the slice; signature dropped.
        let symoff = u32_at(&got, ca_sym + 8).unwrap();
        assert_eq!(symoff, 0x5100);
        assert_eq!(u32_at(&got, ca_fs + 8).unwrap(), 0x5400);
        assert_eq!(u32_at(&got, ca_sig + 8).unwrap(), 0);
        assert_eq!(u32_at(&got, ca_sig + 12).unwrap(), 0);
        // DYLD_INFO: offsets ride the slice, sizes (byte counts) stay —
        // the bind size (0x4405) is a slice key and must not remap.
        assert_eq!(u32_at(&got, ca_di + 8).unwrap(), 0x5400);
        assert_eq!(u32_at(&got, ca_di + 12).unwrap(), 0x10);
        assert_eq!(u32_at(&got, ca_di + 16).unwrap(), 0);
        assert_eq!(u32_at(&got, ca_di + 20).unwrap(), 0x4405);
        assert_eq!(u32_at(&got, ca_di + 24).unwrap(), 0x5100);
        assert_eq!(u32_at(&got, ca_di + 28).unwrap(), 0x20);
        // Rebuilt strings: index 0 is the sentinel name, then si 1 ->
        // "ab" (2), si 4 -> "cd" (5).
        let stroff = u32_at(&got, ca_sym + 16).unwrap();
        assert_eq!(stroff, 0x5410); // right after the 0x410-byte slice, 16-aligned
        assert_eq!(u32_at(&got, ca_sym + 20).unwrap(), 8);
        assert_eq!(&got[stroff as usize..stroff as usize + 8], b"n\0ab\0cd\0");
        // nlist entries re-indexed inside the slice.
        assert_eq!(u32_at(&got, symoff as usize).unwrap(), 2);
        assert_eq!(u32_at(&got, symoff as usize + 16).unwrap(), 5);
        assert_eq!(got.len(), (stroff + 8) as usize);

        // Image 2: last image of the region; its __TEXT runs to region end.
        let got2 = std::fs::read(out.join("usr/lib/libbar.dylib")).unwrap();
        let t2f = u64_at(&got2, 32 + 40).unwrap();
        assert_eq!(t2f, 0x4000);
        assert_eq!(u64_at(&got2, 32 + 48).unwrap(), 0x1000);
        let le2 = u64_at(&got2, 32 + 72 + 40).unwrap();
        assert_eq!(u64_at(&got2, 32 + 72 + 48).unwrap(), 0x10);
        assert_eq!(u32_at(&got2, 32 + 144 + 8).unwrap(), le2 as u32);
        assert_eq!(u32_at(&got2, le2 as usize).unwrap(), 2); // n_strx 4 -> "cd", past the sentinel
                                                             // Its __TEXT slice begins with image 2's own Mach-O header.
        assert_eq!(
            u32::from_le_bytes(got2[0x4000..0x4004].try_into().unwrap()),
            MH_MAGIC_64
        );
        // The fill begins after its header + commands (200 bytes).
        assert_eq!(&got2[0x4000 + 200..0x4000 + 204], &[0x22, 0x22, 0x22, 0x22]);
    }

    /// The base file's table slices a part's mapping into finer regions,
    /// and the part's bytes under such a slice are not the image's: reads
    /// must follow the region that starts latest, not the one that spans.
    /// LLDB 21's ObjC trampoline SIGSEGVs when libobjc.A.dylib loads from
    /// disk (measured on the device), so the sysroot deliberately omits
    /// that image; every other image explodes normally.
    #[test]
    fn explode_leaves_the_trampoline_image_to_device_memory() {
        let root = std::env::temp_dir().join(format!("xtool-dsc-objc-{}", std::process::id()));
        fixture(&root);
        let base_path = root.join("dyld_shared_cache_arm64e");
        let mut base = std::fs::read(&base_path).unwrap();
        let p2 = "/usr/lib/libobjc.A.dylib";
        base[0x240..0x240 + p2.len()].copy_from_slice(p2.as_bytes());
        std::fs::write(&base_path, &base).unwrap();
        let out = root.join("sysroot");
        assert_eq!(explode(&root, &out).unwrap(), 1);
        assert!(out.join("usr/lib/libfoo.dylib").exists());
        assert!(!out.join("usr/lib/libobjc.A.dylib").exists());
        assert!(!out.join("usr/lib/libbar.dylib").exists());
    }

    #[test]
    fn a_nested_mapping_wins_over_the_region_that_spans_it() {
        let root = std::env::temp_dir().join(format!("xtool-dsc-nested-{}", std::process::id()));
        let (text, _le) = fixture(&root);
        // Hide image 2 in the part that spans it: its page becomes decoy,
        // while the base file maps the real bytes as a nested region.
        let part_path = root.join("dyld_shared_cache_arm64e.01");
        let mut part = std::fs::read(&part_path).unwrap();
        part[0x5000..0x6000].fill(0xff);
        std::fs::write(&part_path, &part).unwrap();

        // Image 2 verbatim: 2 segments + symtab, 0x22 payload fill.
        let mut image2 = vec![0u8; 0x1000];
        image2[..4].copy_from_slice(&MH_MAGIC_64.to_le_bytes());
        image2[16..20].copy_from_slice(&3u32.to_le_bytes());
        image2[20..24].copy_from_slice(&168u32.to_le_bytes());
        image2[32..104].copy_from_slice(&segment("__TEXT", TEXT_REGION + 0x1000, 0x1000, 0x1000));
        image2[104..176].copy_from_slice(&segment("__LINKEDIT", LE_REGION, 0x4000, 0x2000));
        image2[176..180].copy_from_slice(&LC_SYMTAB.to_le_bytes());
        image2[180..184].copy_from_slice(&24u32.to_le_bytes());
        image2[184..188].copy_from_slice(&0x4140u32.to_le_bytes());
        image2[188..192].copy_from_slice(&1u32.to_le_bytes());
        image2[192..196].copy_from_slice(&0x4200u32.to_le_bytes());
        image2[196..200].copy_from_slice(&8u32.to_le_bytes());
        image2[200..].fill(0x22);

        let mut base = vec![0u8; 0x1800];
        base[..MAGIC.len()].copy_from_slice(MAGIC);
        base[0x10..0x14].copy_from_slice(&0x100u32.to_le_bytes());
        base[0x14..0x18].copy_from_slice(&1u32.to_le_bytes());
        base[0x88..0x8c].copy_from_slice(&0x180u32.to_le_bytes());
        base[0x90..0x94].copy_from_slice(&2u32.to_le_bytes());
        base[0x100..0x108].copy_from_slice(&(TEXT_REGION + 0x1000).to_le_bytes());
        base[0x108..0x110].copy_from_slice(&0x1000u64.to_le_bytes());
        base[0x110..0x118].copy_from_slice(&0x800u64.to_le_bytes());
        base[0x180 + 16..0x180 + 24].copy_from_slice(&TEXT_REGION.to_le_bytes());
        base[0x180 + 28..0x180 + 32].copy_from_slice(&0x280u32.to_le_bytes());
        base[0x1a0 + 16..0x1a0 + 24].copy_from_slice(&(TEXT_REGION + 0x1000).to_le_bytes());
        base[0x1a0 + 28..0x1a0 + 32].copy_from_slice(&0x2c0u32.to_le_bytes());
        let p1 = "/usr/lib/libfoo.dylib";
        base[0x280..0x280 + p1.len()].copy_from_slice(p1.as_bytes());
        let p2 = "/usr/lib/libbar.dylib";
        base[0x2c0..0x2c0 + p2.len()].copy_from_slice(p2.as_bytes());
        base[0x800..0x800 + 0x1000].copy_from_slice(&image2);
        std::fs::write(root.join("dyld_shared_cache_arm64e"), &base).unwrap();

        let out = root.join("sysroot");
        assert_eq!(explode(&root, &out).unwrap(), 2);
        // Image 1 came from the part that spans it, image 2 from the base
        // file's nested region — the decoy page was never read.
        let foo = std::fs::read(out.join("usr/lib/libfoo.dylib")).unwrap();
        let tf = u64_at(&foo, 32 + 40).unwrap();
        assert_eq!(&foo[tf as usize..(tf + 0x1000) as usize], &text[..0x1000]);
        let bar = std::fs::read(out.join("usr/lib/libbar.dylib")).unwrap();
        assert_eq!(
            u32::from_le_bytes(bar[..4].try_into().unwrap()),
            MH_MAGIC_64,
            "image 2 read the decoy page"
        );
        let bf = u64_at(&bar, 32 + 40).unwrap();
        assert_eq!(bar[bf as usize + 0x100] & 0xf0, 0x20); // 0x22 payload fill
    }

    /// A download carries the iOS cache and a DriverKit cache; a cache's
    /// parts are siblings, and merging two address spaces breaks reads.
    #[test]
    fn a_second_cache_in_the_download_does_not_pollute_the_first() {
        let root =
            std::env::temp_dir().join(format!("xtool-dsc-two-caches-{}", std::process::id()));
        let (text, _le) = fixture(&root);
        // Sorted after the OS cache's parts, so a merged read of address
        // TEXT_REGION would land on this decoy.
        let driverkit = root.join("z/DriverKit");
        std::fs::create_dir_all(&driverkit).unwrap();
        std::fs::write(driverkit.join("dyld_shared_cache_arm64e"), base_head(1)).unwrap();
        let mut decoy = base_head(1);
        decoy[0x100..0x108].copy_from_slice(&TEXT_REGION.to_le_bytes());
        decoy[0x108..0x110].copy_from_slice(&0x2000u64.to_le_bytes());
        decoy[0x110..0x118].copy_from_slice(&0x400u64.to_le_bytes());
        decoy.extend_from_slice(&vec![0xffu8; 0x2000]);
        std::fs::write(driverkit.join("dyld_shared_cache_arm64e.01"), &decoy).unwrap();

        let out = root.join("sysroot");
        assert_eq!(explode(&root, &out).unwrap(), 2);
        let foo = std::fs::read(out.join("usr/lib/libfoo.dylib")).unwrap();
        let tf = u64_at(&foo, 32 + 40).unwrap();
        assert_eq!(&foo[tf as usize..(tf + 0x1000) as usize], &text[..0x1000]);
    }

    /// A base file naming `images` images, with one mapping slot at 0x100.
    fn base_head(images: u32) -> Vec<u8> {
        let mut head = vec![0u8; 0x400];
        head[..MAGIC.len()].copy_from_slice(MAGIC);
        head[0x10..0x14].copy_from_slice(&0x100u32.to_le_bytes());
        head[0x14..0x18].copy_from_slice(&1u32.to_le_bytes());
        head[IMAGES_COUNT..IMAGES_COUNT + 4].copy_from_slice(&images.to_le_bytes());
        head
    }

    #[test]
    fn a_path_escaping_the_sysroot_is_rejected() {
        let root = std::env::temp_dir().join(format!("xtool-dsc-escape-{}", std::process::id()));
        fixture(&root);
        let base_path = root.join("dyld_shared_cache_arm64e");
        let mut base = std::fs::read(&base_path).unwrap();
        base[0x200..0x200 + 9].copy_from_slice(b"../evil/x");
        std::fs::write(&base_path, &base).unwrap();
        let cache = Cache::open(&root).unwrap();
        let mut files = HashMap::new();
        let err = cache
            .extract(&mut files, &cache.images()[0], &root.join("sysroot"))
            .unwrap_err();
        assert!(err.to_string().contains("outside the sysroot"), "{err}");
    }
}
