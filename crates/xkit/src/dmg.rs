//! Reading Apple disk images (`.dmg`), the format older Xcodes ship in.
//!
//! Xcode 4.3 through 8 came as a UDIF image: a block table that maps the
//! sectors of a virtual disk to runs of the file, each stored raw, zeroed
//! or compressed, with the table itself in an XML property list that a
//! 512-byte `koly` trailer points at. The disk holds an Apple partition
//! map and an HFS+ volume, which carries `Xcode.app`. [`extract_matching`]
//! walks the volume's catalog and writes the files a filter wants, so
//! `xtool sdk import` takes the image as it was downloaded, the way it takes
//! a `.xip`. Nothing is mounted and no tool outside this process runs.
//!
//! The layouts are Apple's: Technical Note TN1150 for HFS+, and the UDIF
//! structures as the images themselves spell them.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs;
use std::io::{Cursor, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};

use flate2::read::ZlibDecoder;

use crate::{Error, Result};

const SECTOR: u64 = 512;

/// The UDIF chunk kinds. Zero-filled and ignored runs read as zeros; the
/// comment and terminator entries carry no data.
const CHUNK_ZERO: u32 = 0x0000_0000;
const CHUNK_RAW: u32 = 0x0000_0001;
const CHUNK_IGNORE: u32 = 0x0000_0002;
const CHUNK_ADC: u32 = 0x8000_0004;
const CHUNK_ZLIB: u32 = 0x8000_0005;
const CHUNK_BZIP2: u32 = 0x8000_0006;
const CHUNK_LZFSE: u32 = 0x8000_0007;
const CHUNK_LZMA: u32 = 0x8000_0008;
const CHUNK_COMMENT: u32 = 0x7fff_fffe;
const CHUNK_END: u32 = 0xffff_ffff;

/// How many decompressed chunks stay in memory. A chunk is usually 1 MiB,
/// and the catalog's nodes are read in an order that revisits a few.
const CACHE_CHUNKS: usize = 32;

/// One run of the virtual disk.
#[derive(Debug, Clone)]
struct Chunk {
    kind: u32,
    /// The first sector it covers, counted from the start of the disk.
    sector: u64,
    sectors: u64,
    /// Where its stored bytes start in the file, and how many there are.
    offset: u64,
    length: u64,
}

/// A UDIF image as a disk that can be read at any offset: a file, or an
/// image held in memory.
pub struct Image<S = fs::File> {
    file: S,
    chunks: Vec<Chunk>,
    /// The partitions the block table names, as (name, first sector).
    partitions: Vec<(String, u64)>,
    cache: HashMap<usize, Vec<u8>>,
    order: VecDeque<usize>,
}

impl Image {
    pub fn open(path: &Path) -> Result<Image> {
        let file = fs::File::open(path)?;
        let size = file.metadata()?.len();
        Image::read(file, size, &path.display().to_string())
    }
}

impl Image<Cursor<Vec<u8>>> {
    /// An image that is already in memory, such as one read out of a package.
    pub fn from_bytes(bytes: Vec<u8>, label: &str) -> Result<Self> {
        let size = bytes.len() as u64;
        Image::read(Cursor::new(bytes), size, label)
    }
}

impl<S: Read + Seek> Image<S> {
    fn read(mut file: S, size: u64, label: &str) -> Result<Image<S>> {
        if size < SECTOR {
            return Err(Error::msg(format!(
                "{label} is too short to be a disk image"
            )));
        }
        let mut trailer = [0u8; 512];
        file.seek(SeekFrom::Start(size - SECTOR))?;
        file.read_exact(&mut trailer)?;
        if &trailer[..4] != b"koly" {
            return Err(Error::msg(format!(
                "{label} is not a UDIF disk image: no `koly` trailer"
            )));
        }
        let data_fork = be64(&trailer, 0x18);
        let xml_offset = be64(&trailer, 0xd8);
        let xml_length = be64(&trailer, 0xe0);
        if xml_length == 0 || xml_offset + xml_length > size {
            return Err(Error::msg(format!(
                "{label} keeps its block table in a resource fork, which xtool does not read"
            )));
        }
        let mut xml = vec![0u8; xml_length as usize];
        file.seek(SeekFrom::Start(xml_offset))?;
        file.read_exact(&mut xml)?;
        let table: plist::Value = plist::from_bytes(&xml)
            .map_err(|e| Error::msg(format!("the image's block table is unreadable: {e}")))?;
        let entries = table
            .as_dictionary()
            .and_then(|d| d.get("resource-fork"))
            .and_then(|v| v.as_dictionary())
            .and_then(|d| d.get("blkx"))
            .and_then(|v| v.as_array())
            .ok_or_else(|| Error::msg("the image's block table names no partitions"))?;
        let mut chunks = Vec::new();
        let mut partitions = Vec::new();
        for entry in entries {
            let Some(entry) = entry.as_dictionary() else {
                continue;
            };
            let name = entry
                .get("Name")
                .or_else(|| entry.get("CFName"))
                .and_then(|v| v.as_string())
                .unwrap_or_default()
                .to_owned();
            let Some(data) = entry.get("Data").and_then(|v| v.as_data()) else {
                continue;
            };
            let (first, mut found) = parse_mish(data, data_fork)?;
            partitions.push((name, first));
            chunks.append(&mut found);
        }
        chunks.sort_by_key(|c| c.sector);
        Ok(Image {
            file,
            chunks,
            partitions,
            cache: HashMap::new(),
            order: VecDeque::new(),
        })
    }

    /// The byte offset of the first HFS+ volume on the disk. The partition
    /// is found by its contents, since a volume header is what makes one.
    pub fn hfs_volume(&mut self) -> Result<u64> {
        let mut candidates: Vec<u64> = self
            .partitions
            .iter()
            .filter(|(name, _)| name.contains("Apple_HFS"))
            .map(|(_, first)| *first)
            .collect();
        // An image without a partition map is one bare volume at sector 0.
        candidates.push(0);
        for first in candidates {
            let base = first * SECTOR;
            let mut signature = [0u8; 2];
            if self.read_at(base + 1024, &mut signature).is_ok()
                && (&signature == b"H+" || &signature == b"HX")
            {
                return Ok(base);
            }
        }
        Err(Error::msg(
            "the disk image holds no HFS+ volume; only HFS+ images are read",
        ))
    }

    /// Fill `buf` from the virtual disk at `offset`.
    pub fn read_at(&mut self, mut offset: u64, mut buf: &mut [u8]) -> Result<()> {
        while !buf.is_empty() {
            let sector = offset / SECTOR;
            let index = match self.chunks.binary_search_by(|c| c.sector.cmp(&sector)) {
                Ok(i) => i,
                Err(0) => return Err(Error::msg("a read lands before the disk's first run")),
                Err(i) => i - 1,
            };
            let chunk = self.chunks[index].clone();
            let start = chunk.sector * SECTOR;
            let end = start + chunk.sectors * SECTOR;
            if offset >= end {
                return Err(Error::msg(format!(
                    "a read at byte {offset} lands past the disk's runs"
                )));
            }
            let within = (offset - start) as usize;
            let take = buf.len().min((end - offset) as usize);
            match chunk.kind {
                CHUNK_ZERO | CHUNK_IGNORE => buf[..take].fill(0),
                CHUNK_RAW => {
                    self.file
                        .seek(SeekFrom::Start(chunk.offset + within as u64))?;
                    self.file.read_exact(&mut buf[..take])?;
                }
                _ => {
                    let data = self.decoded(index, &chunk)?;
                    let have = data.len().saturating_sub(within).min(take);
                    buf[..have].copy_from_slice(&data[within..within + have]);
                    buf[have..take].fill(0);
                }
            }
            offset += take as u64;
            buf = &mut buf[take..];
        }
        Ok(())
    }

    /// A compressed run's bytes, from the cache or decoded now.
    fn decoded(&mut self, index: usize, chunk: &Chunk) -> Result<&Vec<u8>> {
        if !self.cache.contains_key(&index) {
            let mut stored = vec![0u8; chunk.length as usize];
            self.file.seek(SeekFrom::Start(chunk.offset))?;
            self.file.read_exact(&mut stored)?;
            let expected = (chunk.sectors * SECTOR) as usize;
            let data = match chunk.kind {
                CHUNK_ZLIB => {
                    let mut out = Vec::with_capacity(expected);
                    ZlibDecoder::new(&stored[..])
                        .read_to_end(&mut out)
                        .map_err(|e| {
                            Error::msg(format!("a zlib run of the image is corrupt: {e}"))
                        })?;
                    out
                }
                kind => return Err(unsupported(kind)),
            };
            if self.order.len() >= CACHE_CHUNKS {
                if let Some(old) = self.order.pop_front() {
                    self.cache.remove(&old);
                }
            }
            self.order.push_back(index);
            self.cache.insert(index, data);
        }
        Ok(&self.cache[&index])
    }
}

fn unsupported(kind: u32) -> Error {
    let name = match kind {
        CHUNK_ADC => "ADC (UDCO)",
        CHUNK_BZIP2 => "bzip2 (UDBZ)",
        CHUNK_LZFSE => "LZFSE (ULFO)",
        CHUNK_LZMA => "LZMA (ULMO)",
        _ => "an unknown codec",
    };
    Error::msg(format!(
        "the disk image is compressed with {name}, which xtool does not read; \
         zlib (UDZO) and uncompressed images are read"
    ))
}

/// One partition's `mish` block: its first sector, and its runs with their
/// sectors made absolute and their offsets made file offsets.
fn parse_mish(data: &[u8], data_fork: u64) -> Result<(u64, Vec<Chunk>)> {
    if data.len() < 204 || &data[..4] != b"mish" {
        return Err(Error::msg(
            "a partition's block table is not a `mish` block",
        ));
    }
    let first = be64(data, 8);
    let base = data_fork + be64(data, 24);
    let count = be32(data, 200) as usize;
    if data.len() < 204 + count * 40 {
        return Err(Error::msg("a partition's block table is truncated"));
    }
    let mut chunks = Vec::with_capacity(count);
    for i in 0..count {
        let at = 204 + i * 40;
        let kind = be32(data, at);
        if kind == CHUNK_COMMENT || kind == CHUNK_END {
            continue;
        }
        chunks.push(Chunk {
            kind,
            sector: first + be64(data, at + 8),
            sectors: be64(data, at + 16),
            offset: base + be64(data, at + 24),
            length: be64(data, at + 32),
        });
    }
    Ok((
        first,
        chunks.into_iter().filter(|c| c.sectors > 0).collect(),
    ))
}

fn be16(b: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([b[at], b[at + 1]])
}

fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(b[at..at + 4].try_into().unwrap())
}

fn be64(b: &[u8], at: usize) -> u64 {
    u64::from_be_bytes(b[at..at + 8].try_into().unwrap())
}

// HFS+, after TN1150.

const ROOT_FOLDER: u32 = 2;
const FOLDER_RECORD: u16 = 1;
const FILE_RECORD: u16 = 2;
const FORK_DATA: u8 = 0x00;
const FORK_RESOURCE: u8 = 0xff;
/// An attribute record whose value is stored in the record itself.
const ATTR_INLINE: u32 = 0x10;
const S_IFMT: u16 = 0o170000;
const S_IFLNK: u16 = 0o120000;
/// `UF_COMPRESSED`: the file's bytes live in a decmpfs attribute.
const UF_COMPRESSED: u8 = 0x20;
/// A file hard link's Finder type and creator: `hlnk` / `hfs+`.
const HARD_LINK: (u32, u32) = (0x686c_6e6b, 0x6866_732b);
/// The hidden folder whose `iNode<n>` files are the hard links' data.
const PRIVATE_DATA: &str = "\0\0\0\0HFS+ Private Data";

/// A fork: its size and the allocation-block extents that hold it.
#[derive(Debug, Clone, Default)]
struct Fork {
    size: u64,
    blocks: u32,
    extents: Vec<(u32, u32)>,
}

fn parse_fork(b: &[u8]) -> Fork {
    let mut extents = Vec::new();
    for i in 0..8 {
        let start = be32(b, 16 + i * 8);
        let count = be32(b, 20 + i * 8);
        if count > 0 {
            extents.push((start, count));
        }
    }
    Fork {
        size: be64(b, 0),
        blocks: be32(b, 12),
        extents,
    }
}

#[derive(Debug, Clone)]
struct File {
    parent: u32,
    name: String,
    id: u32,
    mode: u16,
    owner_flags: u8,
    finder: (u32, u32),
    special: u32,
    data: Fork,
    resource: Fork,
}

/// An HFS+ volume on an image: its catalog read into memory.
pub struct Volume<'a, S = fs::File> {
    image: &'a mut Image<S>,
    base: u64,
    block_size: u64,
    /// Extents past a fork's first eight, by (file id, fork type).
    overflow: HashMap<(u32, u8), Extents>,
    folders: HashMap<u32, (u32, String)>,
    files: Vec<File>,
    /// The `com.apple.decmpfs` attribute of every compressed file, by id.
    decmpfs: HashMap<u32, Vec<u8>>,
}

impl<'a, S: Read + Seek> Volume<'a, S> {
    pub fn open(image: &'a mut Image<S>) -> Result<Volume<'a, S>> {
        let base = image.hfs_volume()?;
        let mut header = [0u8; 512];
        image.read_at(base + 1024, &mut header)?;
        let block_size = be32(&header, 40) as u64;
        if block_size == 0 || !block_size.is_power_of_two() {
            return Err(Error::msg("the HFS+ volume header names no block size"));
        }
        let extents_fork = parse_fork(&header[192..272]);
        let catalog_fork = parse_fork(&header[272..352]);
        let attributes_fork = parse_fork(&header[352..432]);
        let mut volume = Volume {
            image,
            base,
            block_size,
            overflow: HashMap::new(),
            folders: HashMap::new(),
            files: Vec::new(),
            decmpfs: HashMap::new(),
        };
        // The extents overflow file never overflows itself.
        let extents = volume.read_fork(&extents_fork, 3, FORK_DATA)?;
        volume.overflow = parse_overflow(&extents)?;
        let catalog = volume.read_fork(&catalog_fork, 4, FORK_DATA)?;
        volume.read_catalog(&catalog)?;
        if attributes_fork.size > 0 {
            let attributes = volume.read_fork(&attributes_fork, 8, FORK_DATA)?;
            volume.decmpfs = parse_decmpfs_attributes(&attributes)?;
        }
        Ok(volume)
    }

    /// The whole of one fork, its overflow extents included.
    fn read_fork(&mut self, fork: &Fork, id: u32, kind: u8) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(fork.size as usize);
        self.copy_fork(fork, id, kind, &mut out)?;
        Ok(out)
    }

    fn extents_of(&self, fork: &Fork, id: u32, kind: u8) -> Result<Vec<(u32, u32)>> {
        let mut extents = fork.extents.clone();
        let inline: u64 = extents.iter().map(|e| e.1 as u64).sum();
        if inline < fork.blocks as u64 {
            match self.overflow.get(&(id, kind)) {
                Some(more) => extents.extend_from_slice(more),
                None => {
                    return Err(Error::msg(format!(
                        "file {id} names {} blocks, its extents {inline}",
                        fork.blocks
                    )))
                }
            }
        }
        Ok(extents)
    }

    /// Stream one fork into `out`, a megabyte at a time.
    fn copy_fork(&mut self, fork: &Fork, id: u32, kind: u8, out: &mut impl Write) -> Result<()> {
        let extents = self.extents_of(fork, id, kind)?;
        let mut left = fork.size;
        let mut buf = vec![0u8; 1 << 20];
        for (start, count) in extents {
            let mut at = self.base + start as u64 * self.block_size;
            let mut span = (count as u64 * self.block_size).min(left);
            while span > 0 {
                let take = span.min(buf.len() as u64) as usize;
                self.image.read_at(at, &mut buf[..take])?;
                out.write_all(&buf[..take])?;
                at += take as u64;
                span -= take as u64;
                left -= take as u64;
            }
            if left == 0 {
                break;
            }
        }
        if left > 0 {
            return Err(Error::msg(format!(
                "file {id}'s extents end {left} bytes before its size"
            )));
        }
        Ok(())
    }

    fn read_catalog(&mut self, catalog: &[u8]) -> Result<()> {
        for record in leaf_records(catalog)? {
            let key_length = be16(record, 0) as usize;
            if key_length < 6 || record.len() < 2 + key_length + 2 {
                continue;
            }
            let parent = be32(record, 2);
            let name_length = be16(record, 6) as usize;
            if 8 + name_length * 2 > 2 + key_length {
                return Err(Error::msg("a catalog key's name runs past the key"));
            }
            let name = utf16_name(&record[8..8 + name_length * 2]);
            let body = &record[2 + key_length..];
            match be16(body, 0) {
                FOLDER_RECORD if body.len() >= 88 => {
                    self.folders.insert(be32(body, 8), (parent, name));
                }
                FILE_RECORD if body.len() >= 248 => self.files.push(File {
                    parent,
                    name,
                    id: be32(body, 8),
                    owner_flags: body[41],
                    mode: be16(body, 42),
                    special: be32(body, 44),
                    finder: (be32(body, 48), be32(body, 52)),
                    data: parse_fork(&body[88..168]),
                    resource: parse_fork(&body[168..248]),
                }),
                _ => {}
            }
        }
        Ok(())
    }

    /// The path of a folder from the volume's root, or `None` for the root
    /// itself and for anything under the hidden metadata folders.
    fn folder_path(&self, mut id: u32, memo: &mut HashMap<u32, Option<String>>) -> Option<String> {
        let start = id;
        if let Some(known) = memo.get(&id) {
            return known.clone();
        }
        let mut parts = Vec::new();
        while id != ROOT_FOLDER {
            let Some((parent, name)) = self.folders.get(&id) else {
                memo.insert(start, None);
                return None;
            };
            parts.push(name.clone());
            id = *parent;
            if parts.len() > 512 {
                memo.insert(start, None);
                return None;
            }
        }
        parts.reverse();
        let path = parts.join("/");
        memo.insert(start, Some(path.clone()));
        Some(path)
    }
}

impl<S: Read + Seek> Volume<'_, S> {
    /// A compressed file's bytes. HFS+ compression keeps a file's data in its
    /// `com.apple.decmpfs` attribute, after a 16-byte header naming the codec
    /// and the size: inline for a small file (type 3), or in the resource
    /// fork as a table of 64 KiB zlib blocks (type 4). Those are the codecs
    /// of the Mac OS X releases older Xcodes were built on.
    fn decompressed(&mut self, file: &File, path: &str) -> Result<Vec<u8>> {
        let header = self.decmpfs.get(&file.id).cloned().ok_or_else(|| {
            Error::msg(format!("{path} is compressed but has no decmpfs attribute"))
        })?;
        if header.len() < 16 || &header[..4] != b"fpmc" {
            return Err(Error::msg(format!(
                "{path}'s decmpfs attribute has no header"
            )));
        }
        let kind = u32::from_le_bytes(header[4..8].try_into().unwrap());
        let size = u64::from_le_bytes(header[8..16].try_into().unwrap()) as usize;
        let out = match kind {
            3 => decode_block(&header[16..], size)?,
            4 => {
                let fork = self.read_fork(&file.resource, file.id, FORK_RESOURCE)?;
                decode_resource(&fork, size).map_err(|e| Error::msg(format!("{path}: {e}")))?
            }
            other => {
                return Err(Error::msg(format!(
                    "{path} uses HFS+ compression type {other}; xtool reads the zlib types 3 and 4"
                )))
            }
        };
        if out.len() != size {
            return Err(Error::msg(format!(
                "{path} decompressed to {} bytes, not the {size} its header names",
                out.len()
            )));
        }
        Ok(out)
    }
}

/// One compressed block: zlib, or stored as is behind a `0xFF` marker byte
/// (the low nibble set marks it), which is how incompressible data is kept.
fn decode_block(block: &[u8], limit: usize) -> Result<Vec<u8>> {
    match block.first() {
        None => Ok(Vec::new()),
        Some(&marker) if marker & 0x0f == 0x0f => Ok(block[1..].to_vec()),
        Some(_) => {
            let mut out = Vec::with_capacity(limit.min(1 << 16));
            ZlibDecoder::new(block)
                .read_to_end(&mut out)
                .map_err(|e| Error::msg(format!("a compressed block is corrupt: {e}")))?;
            Ok(out)
        }
    }
}

/// A type-4 resource fork: the classic resource header, whose first word
/// names where the data starts, then a length word and the block table
/// (little-endian: a count, then offset/size pairs counted from just past
/// the length word).
fn decode_resource(fork: &[u8], size: usize) -> Result<Vec<u8>> {
    if fork.len() < 0x104 + 4 {
        return Err(Error::msg("the compressed resource fork is truncated"));
    }
    let data = be32(fork, 0) as usize;
    let table = data + 4;
    let count = fork
        .get(table..table + 4)
        .map(|b| u32::from_le_bytes(b.try_into().unwrap()) as usize)
        .ok_or_else(|| Error::msg("the compressed resource fork has no block table"))?;
    let mut out = Vec::with_capacity(size);
    for i in 0..count {
        let at = table + 4 + i * 8;
        let entry = fork
            .get(at..at + 8)
            .ok_or_else(|| Error::msg("the block table runs past the fork"))?;
        let offset = u32::from_le_bytes(entry[..4].try_into().unwrap()) as usize;
        let length = u32::from_le_bytes(entry[4..].try_into().unwrap()) as usize;
        let block = fork
            .get(table + offset..table + offset + length)
            .ok_or_else(|| Error::msg("a compressed block lies past the fork"))?;
        out.extend_from_slice(&decode_block(block, size - out.len().min(size))?);
    }
    Ok(out)
}

/// The attributes file's `com.apple.decmpfs` values, by file id. Only inline
/// values are kept: that is where HFS+ compression writes its header.
fn parse_decmpfs_attributes(tree: &[u8]) -> Result<HashMap<u32, Vec<u8>>> {
    let mut out = HashMap::new();
    for record in leaf_records(tree)? {
        // Key: length, pad, file id, start block, then the name as UTF-16.
        if record.len() < 14 {
            continue;
        }
        let key_length = be16(record, 0) as usize;
        let id = be32(record, 4);
        let name_length = be16(record, 12) as usize;
        if 14 + name_length * 2 > record.len() || 2 + key_length + 16 > record.len() {
            continue;
        }
        if utf16_name(&record[14..14 + name_length * 2]) != "com.apple.decmpfs" {
            continue;
        }
        let body = &record[2 + key_length..];
        if be32(body, 0) != ATTR_INLINE {
            continue;
        }
        let size = be32(body, 12) as usize;
        if let Some(value) = body.get(16..16 + size) {
            out.insert(id, value.to_vec());
        }
    }
    Ok(out)
}

/// A fork's runs of allocation blocks, as (first block, count).
type Extents = Vec<(u32, u32)>;

/// Every record of every leaf node of a B-tree file, in key order.
fn leaf_records(tree: &[u8]) -> Result<Vec<&[u8]>> {
    if tree.len() < 512 {
        return Err(Error::msg("an HFS+ B-tree is shorter than its header node"));
    }
    let node_size = be16(tree, 32) as usize;
    let mut node = be32(tree, 24) as usize;
    if node_size < 512 || tree.len() < node_size {
        return Err(Error::msg("an HFS+ B-tree names an impossible node size"));
    }
    let mut out = Vec::new();
    let mut seen = 0usize;
    while node != 0 {
        seen += 1;
        if seen > tree.len() / node_size {
            return Err(Error::msg("an HFS+ B-tree's leaves form a loop"));
        }
        let start = node * node_size;
        let Some(bytes) = tree.get(start..start + node_size) else {
            return Err(Error::msg("an HFS+ B-tree links past its end"));
        };
        if bytes[8] as i8 != -1 {
            return Err(Error::msg(
                "an HFS+ B-tree's leaf chain reaches a non-leaf node",
            ));
        }
        let count = be16(bytes, 10) as usize;
        let offsets: Vec<usize> = (0..=count)
            .map(|i| be16(bytes, node_size - 2 * (i + 1)) as usize)
            .collect();
        for i in 0..count {
            let (from, to) = (offsets[i], offsets[i + 1]);
            if from < 14 || to > node_size - 2 * (count + 1) || from > to {
                return Err(Error::msg("an HFS+ B-tree record lies outside its node"));
            }
            out.push(&bytes[from..to]);
        }
        node = be32(bytes, 0) as usize;
    }
    Ok(out)
}

/// The extents overflow file, by (file id, fork type), each file's runs in
/// the order of the blocks they start at.
fn parse_overflow(tree: &[u8]) -> Result<HashMap<(u32, u8), Extents>> {
    let mut runs: BTreeMap<(u32, u8, u32), Extents> = BTreeMap::new();
    if tree.is_empty() {
        return Ok(HashMap::new());
    }
    for record in leaf_records(tree)? {
        if record.len() < 12 + 64 || be16(record, 0) != 10 {
            continue;
        }
        let kind = record[2];
        let id = be32(record, 4);
        let first = be32(record, 8);
        let mut extents = Vec::new();
        for i in 0..8 {
            let start = be32(record, 12 + i * 8);
            let count = be32(record, 16 + i * 8);
            if count > 0 {
                extents.push((start, count));
            }
        }
        runs.insert((id, kind, first), extents);
    }
    let mut out: HashMap<(u32, u8), Extents> = HashMap::new();
    for ((id, kind, _), extents) in runs {
        out.entry((id, kind)).or_default().extend(extents);
    }
    Ok(out)
}

/// A catalog name: UTF-16, big-endian. HFS+ stores a POSIX `/` as `:`,
/// which stays a `:` here, since no Linux name can hold the slash.
fn utf16_name(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_be_bytes(*pair))
        .collect();
    String::from_utf16_lossy(&units)
}

/// Write the files of `dmg` whose volume paths `wanted` accepts under
/// `out_dir`, and return those paths. The paths are the volume's, from its
/// root: `Xcode.app/Contents/...`, the names a `.xip` gives the same files.
/// `progress` hears the bytes written against the bytes wanted.
pub fn extract_matching(
    dmg: &Path,
    out_dir: &Path,
    wanted: &dyn Fn(&str) -> bool,
    mut progress: impl FnMut(u64, u64),
) -> Result<Vec<String>> {
    let mut image = Image::open(dmg)?;
    let mut volume = Volume::open(&mut image)?;
    let (folders, chosen) = volume.select(wanted)?;
    let mut names = Vec::new();
    for path in folders {
        fs::create_dir_all(destination(out_dir, &path)?)?;
        names.push(path);
    }
    let total: u64 = chosen.iter().map(|(_, _, f)| f.data.size).sum();
    let mut done = 0u64;
    for (path, mode, source) in chosen {
        let compressed = source.owner_flags & UF_COMPRESSED != 0;
        let dest = destination(out_dir, &path)?;
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        if dest.symlink_metadata().is_ok() {
            fs::remove_file(&dest)?;
        }
        if mode & S_IFMT == S_IFLNK {
            let target = volume.contents(&source, &path)?;
            std::os::unix::fs::symlink(String::from_utf8_lossy(&target).as_ref(), &dest)?;
        } else {
            let mut out = std::io::BufWriter::new(fs::File::create(&dest)?);
            if compressed {
                let bytes = volume.decompressed(&source, &path)?;
                out.write_all(&bytes)?;
            } else {
                volume.copy_fork(&source.data, source.id, FORK_DATA, &mut out)?;
            }
            out.flush()?;
            drop(out);
            // A file a classic tool wrote carries no mode; read and write it.
            let bits = if mode == 0 {
                0o644
            } else {
                u32::from(mode) & 0o777
            };
            fs::set_permissions(&dest, fs::Permissions::from_mode(bits | 0o200))?;
        }
        done += source.data.size;
        progress(done, total);
        names.push(path);
    }
    Ok(names)
}

/// Hand every regular file of `image` whose volume path `wanted` accepts to
/// `visit`, with its bytes. For small files, such as a developer image's:
/// each is held in memory whole.
pub fn visit_matching<S: Read + Seek>(
    image: &mut Image<S>,
    wanted: &dyn Fn(&str) -> bool,
    visit: &mut dyn FnMut(&str, Vec<u8>) -> Result<()>,
) -> Result<()> {
    let mut volume = Volume::open(image)?;
    let (_, chosen) = volume.select(wanted)?;
    for (path, mode, source) in chosen {
        if mode & S_IFMT == S_IFLNK {
            continue;
        }
        let bytes = volume.contents(&source, &path)?;
        visit(&path, bytes)?;
    }
    Ok(())
}

impl<S: Read + Seek> Volume<'_, S> {
    /// A file's bytes, decompressed when HFS+ compression keeps them.
    fn contents(&mut self, file: &File, path: &str) -> Result<Vec<u8>> {
        if file.owner_flags & UF_COMPRESSED != 0 {
            self.decompressed(file, path)
        } else {
            self.read_fork(&file.data, file.id, FORK_DATA)
        }
    }

    /// The wanted folders, sorted, and the wanted files with their modes and
    /// the records that hold their data, in the order that data lies on the
    /// volume so the image reads forward.
    #[allow(clippy::type_complexity)]
    fn select(
        &self,
        wanted: &dyn Fn(&str) -> bool,
    ) -> Result<(Vec<String>, Vec<(String, u16, File)>)> {
        let volume = self;
        let mut memo = HashMap::new();
        let private = volume
            .folders
            .iter()
            .find(|(_, (parent, name))| *parent == ROOT_FOLDER && name == PRIVATE_DATA)
            .map(|(id, _)| *id);
        // A hard link's data is the `iNode<n>` file in the private folder.
        let inodes: HashMap<String, File> = volume
            .files
            .iter()
            .filter(|f| Some(f.parent) == private)
            .map(|f| (f.name.clone(), f.clone()))
            .collect();
        let mut chosen = Vec::new();
        for file in &volume.files {
            if Some(file.parent) == private {
                continue;
            }
            let Some(dir) = (if file.parent == ROOT_FOLDER {
                Some(String::new())
            } else {
                volume.folder_path(file.parent, &mut memo)
            }) else {
                continue;
            };
            let path = if dir.is_empty() {
                file.name.clone()
            } else {
                format!("{dir}/{}", file.name)
            };
            if !wanted(&path) {
                continue;
            }
            let source = if file.finder == HARD_LINK {
                inodes
                    .get(&format!("iNode{}", file.special))
                    .cloned()
                    .ok_or_else(|| {
                        Error::msg(format!("{path} is a hard link to a missing inode"))
                    })?
            } else {
                file.clone()
            };
            chosen.push((path, file.mode, source));
        }
        let mut folders: Vec<String> = volume
            .folders
            .keys()
            .filter_map(|id| volume.folder_path(*id, &mut memo))
            .filter(|path| !path.is_empty() && !path.starts_with(PRIVATE_DATA) && wanted(path))
            .collect();
        folders.sort();
        chosen.sort_by_key(|(_, _, f)| f.data.extents.first().map(|e| e.0).unwrap_or(0));
        Ok((folders, chosen))
    }
}

/// `name` as a path under `out_dir`, refusing anything that escapes it.
fn destination(out_dir: &Path, name: &str) -> Result<PathBuf> {
    let mut dest = out_dir.to_path_buf();
    for part in Path::new(name).components() {
        match part {
            Component::Normal(part) => dest.push(part),
            Component::CurDir => {}
            _ => {
                return Err(Error::msg(format!(
                    "the disk image names '{name}', which escapes the output directory"
                )))
            }
        }
    }
    Ok(dest)
}

/// Is `path` a UDIF image? The format is known by its trailer.
pub fn is_image(path: &Path) -> bool {
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    let Ok(size) = file.metadata().map(|m| m.len()) else {
        return false;
    };
    let mut magic = [0u8; 4];
    size >= SECTOR
        && file.seek(SeekFrom::Start(size - SECTOR)).is_ok()
        && file.read_exact(&mut magic).is_ok()
        && &magic == b"koly"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mish(first: u64, runs: &[(u32, u64, u64, u64, u64)]) -> Vec<u8> {
        let mut d = vec![0u8; 204];
        d[..4].copy_from_slice(b"mish");
        d[8..16].copy_from_slice(&first.to_be_bytes());
        d[200..204].copy_from_slice(&(runs.len() as u32).to_be_bytes());
        for &(kind, sector, sectors, offset, length) in runs {
            d.extend_from_slice(&kind.to_be_bytes());
            d.extend_from_slice(&0u32.to_be_bytes());
            d.extend_from_slice(&sector.to_be_bytes());
            d.extend_from_slice(&sectors.to_be_bytes());
            d.extend_from_slice(&offset.to_be_bytes());
            d.extend_from_slice(&length.to_be_bytes());
        }
        d
    }

    #[test]
    fn a_partitions_runs_are_placed_on_the_disk_and_in_the_file() {
        let data = mish(
            64,
            &[
                (CHUNK_ZLIB, 0, 2048, 100, 900),
                (CHUNK_RAW, 2048, 8, 1000, 4096),
                (CHUNK_IGNORE, 2056, 0, 0, 0),
                (CHUNK_END, 2056, 0, 0, 0),
            ],
        );
        let (first, chunks) = parse_mish(&data, 0).unwrap();
        assert_eq!(first, 64);
        assert_eq!(chunks.len(), 2, "empty runs and the terminator are dropped");
        assert_eq!(chunks[0].sector, 64);
        assert_eq!(chunks[1].sector, 64 + 2048);
        assert_eq!(chunks[1].offset, 1000);
    }

    #[test]
    fn a_block_table_that_is_no_mish_is_refused() {
        assert!(parse_mish(b"nope", 0).is_err());
    }

    #[test]
    fn catalog_names_are_big_endian_utf16() {
        let bytes: Vec<u8> = "Xcode.app"
            .encode_utf16()
            .flat_map(|u| u.to_be_bytes())
            .collect();
        assert_eq!(utf16_name(&bytes), "Xcode.app");
    }

    #[test]
    fn a_fork_keeps_only_the_extents_that_hold_blocks() {
        let mut b = vec![0u8; 80];
        b[..8].copy_from_slice(&5000u64.to_be_bytes());
        b[12..16].copy_from_slice(&2u32.to_be_bytes());
        b[16..20].copy_from_slice(&7u32.to_be_bytes());
        b[20..24].copy_from_slice(&2u32.to_be_bytes());
        let fork = parse_fork(&b);
        assert_eq!(fork.size, 5000);
        assert_eq!(fork.extents, vec![(7, 2)]);
    }

    #[test]
    fn paths_that_escape_are_refused() {
        assert!(destination(Path::new("/out"), "../etc/passwd").is_err());
        assert_eq!(
            destination(Path::new("/out"), "Xcode.app/Contents").unwrap(),
            Path::new("/out/Xcode.app/Contents")
        );
    }
}
