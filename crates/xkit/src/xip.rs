//! Reading Apple's `.xip` installer format.
//!
//! A `.xip` is a `xar` archive holding one file, `Content`: a `pbzx` stream of
//! chunks, each stored raw or compressed. Concatenated, the chunks spell a
//! `cpio` archive in the POSIX ASCII (`070707`) format, which is the layout
//! Xcode's installer ships. [`extract`] streams the whole thing to disk, so
//! `xtool sdk install` can build an SDK straight from the downloaded `.xip`
//! instead of asking the user to run `xip --extract` first.

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::{self, BufReader, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};

use flate2::read::ZlibDecoder;
use lzma_rust2::{LzmaReader, XzReader};
use quick_xml::events::Event;
use quick_xml::reader::Reader;

use crate::{Error, Result};

/// Magic of a `xar` archive.
const XAR_MAGIC: &[u8; 4] = b"xar!";
/// Bytes of the `xar` header this reader understands.
const XAR_HEADER: u64 = 28;
/// Start of an `.xz` stream, the codec Apple's installers use today.
const XZ_MAGIC: [u8; 6] = [0xFD, b'7', b'z', b'X', b'Z', 0x00];
/// Start of xar's older framing: the `.xz` magic minus its fifth byte, over a
/// raw `.lzma` header.
const LZMA_MAGIC: [u8; 5] = [0xFD, b'7', b'z', b'X', b'Z'];
/// The cpio "ASCII" magic. `cpio.h` really does define this as a macro.
const CPIO_MAGIC: &[u8; 6] = b"070707";
/// Size of a `070707` header: the magic, 7 six-digit octal fields, 11 + 6 + 11.
const CPIO_HEADER: usize = 76;

const S_IFMT: u32 = 0o170000;
const S_IFDIR: u32 = 0o040000;
const S_IFREG: u32 = 0o100000;
const S_IFLNK: u32 = 0o120000;
const S_ISVTX: u32 = 0o001000;

/// Unpack the `.xip` at `xip` into `out_dir`, reporting bytes of the archive
/// consumed so far and the archive's size.
///
/// Returns the names of the members that were written, in archive order, so a
/// caller can count the ones it wants and report its own progress.
pub fn extract(xip: &Path, out_dir: &Path, progress: impl FnMut(u64, u64)) -> Result<Vec<String>> {
    extract_matching(xip, out_dir, &|_| true, progress)
}

/// [`extract`], writing only the members `wanted` names. Directories and
/// links are always written, so the wanted files stand in a tree that makes
/// sense; a skipped member is never written, only streamed past. Importing
/// one platform's SDKs from a 10 GB Xcode writes its own gigabytes, not the
/// archive's.
pub fn extract_matching(
    xip: &Path,
    out_dir: &Path,
    wanted: &dyn Fn(&str) -> bool,
    progress: impl FnMut(u64, u64),
) -> Result<Vec<String>> {
    let file = fs::File::open(xip)?;
    let total = file.metadata()?.len();
    let mut reader = Metered::new(BufReader::new(file), total, progress);
    let length = locate_content(&mut reader, total)?;

    let mut names = Vec::new();
    read_archive(
        &mut Pbzx::open(reader.take(length))?,
        out_dir,
        wanted,
        &mut names,
    )?;
    Ok(names)
}

/// Reads the `xar` header and table of contents, leaves `reader` positioned on
/// the `Content` file, and returns how many bytes that file holds.
fn locate_content<R: Read>(reader: &mut R, total: u64) -> Result<u64> {
    let mut magic = [0u8; 4];
    reader
        .read_exact(&mut magic)
        .map_err(|_| Error::msg("not a .xip archive: the header is truncated"))?;
    if &magic != XAR_MAGIC {
        return Err(Error::msg("not a .xip archive: missing the 'xar!' magic"));
    }
    let header_size = u64::from(read_u16(reader)?);
    if read_u16(reader)? != 1 {
        return Err(Error::msg(
            "unsupported .xip archive: unexpected xar version",
        ));
    }
    let toc_compressed = read_u64(reader)?;
    let toc_uncompressed = read_u64(reader)?;
    let _checksum = read_u32(reader)?;

    // Sizes come from the file, so check them before allocating on their say-so.
    if header_size < XAR_HEADER || header_size > total || toc_compressed > total - header_size {
        return Err(Error::msg(
            "corrupt .xip archive: the header is out of bounds",
        ));
    }
    skip(reader, header_size - XAR_HEADER)?;

    let mut compressed = vec![0u8; toc_compressed as usize];
    reader
        .read_exact(&mut compressed)
        .map_err(|_| Error::msg("corrupt .xip archive: the table of contents is truncated"))?;
    let mut toc = String::new();
    ZlibDecoder::new(&compressed[..])
        .take(toc_uncompressed)
        .read_to_string(&mut toc)
        .map_err(|e| {
            Error::msg(format!(
                "corrupt .xip archive: could not decompress the table of contents: {e}"
            ))
        })?;

    let (offset, length) = content_range(&toc)?;
    // A file's offset is measured from the start of the data area, which the
    // reader has just finished, so only the offset itself is skipped.
    skip(reader, offset)?;
    Ok(length)
}

/// Where the `Content` file's data lives, as (offset, length) in the archive's
/// data area, read from `/xar/toc/file` whose `name` is `Content`.
fn content_range(toc: &str) -> Result<(u64, u64)> {
    let mut reader = Reader::from_str(toc);
    reader.config_mut().trim_text(true);
    // The element path we are inside, e.g. ["xar", "toc", "file", "data"].
    let mut path: Vec<String> = Vec::new();
    let mut name = String::new();
    let mut offset = None;
    let mut length = None;

    loop {
        match reader.read_event().map_err(xml_error)? {
            Event::Start(e) => {
                let tag = String::from_utf8_lossy(e.name().as_ref()).into_owned();
                // A fresh `file` entry starts a fresh set of values; `path` is
                // the enclosing path here, so it names the parent of `tag`.
                if tag == "file" && at(&path, &["xar", "toc"]) {
                    name.clear();
                    offset = None;
                    length = None;
                }
                path.push(tag);
            }
            Event::Text(e) => {
                let text = e
                    .decode()
                    .map_err(|e| Error::msg(format!("corrupt .xip archive: {e}")))?
                    .into_owned();
                // The data range lives in `data`'s children, and a file's name
                // is the third element of its `file` entry.
                match path.last().map(String::as_str) {
                    Some("name") if path.len() == 4 => name = text,
                    Some("offset") => offset = text.parse().ok(),
                    Some("length") => length = text.parse().ok(),
                    _ => {}
                }
            }
            Event::End(e) => {
                let tag = String::from_utf8_lossy(e.name().as_ref()).into_owned();
                if tag == "file" && at(&path, &["xar", "toc", "file"]) && name == "Content" {
                    return match (offset, length) {
                        (Some(offset), Some(length)) => Ok((offset, length)),
                        _ => Err(Error::msg(
                            "corrupt .xip archive: the Content entry has no data range",
                        )),
                    };
                }
                path.pop();
            }
            Event::Eof => break,
            _ => {}
        }
    }

    Err(Error::msg(
        "corrupt .xip archive: the table of contents has no Content file",
    ))
}

fn xml_error(e: quick_xml::Error) -> Error {
    Error::msg(format!("corrupt .xip archive: {e}"))
}

/// Whether the reader is inside the element path `expected`.
fn at(path: &[String], expected: &[&str]) -> bool {
    path.len() == expected.len() && path.iter().zip(expected).all(|(a, b)| a == b)
}

/// The decompressed bytes of a `pbzx` stream.
///
/// A chunk is stored raw when its compressed size equals the stream's chunk
/// size, and compressed otherwise; the stream ends with a chunk that is
/// shorter than the chunk size.
struct Pbzx<R> {
    inner: R,
    chunk_size: u64,
    pending: VecDeque<u8>,
    done: bool,
}

impl<R: Read> Pbzx<R> {
    fn open(mut inner: R) -> Result<Self> {
        let mut magic = [0u8; 4];
        inner
            .read_exact(&mut magic)
            .map_err(|_| Error::msg("not a .xip archive: the content is not a pbzx stream"))?;
        if &magic != b"pbzx" {
            return Err(Error::msg(
                "not a .xip archive: the content is not a pbzx stream",
            ));
        }
        let chunk_size = read_u64(&mut inner)?;
        Ok(Self {
            inner,
            chunk_size,
            pending: VecDeque::new(),
            done: false,
        })
    }

    fn next_chunk(&mut self) -> Result<()> {
        let Some(decompressed) = read_u64_opt(&mut self.inner)? else {
            self.done = true;
            return Ok(());
        };
        let compressed = read_u64(&mut self.inner)?;
        let mut block = vec![0u8; usize::try_from(compressed).unwrap_or(usize::MAX)];
        self.inner
            .read_exact(&mut block)
            .map_err(|_| Error::msg("corrupt .xip archive: a pbzx chunk is truncated"))?;

        if compressed == self.chunk_size {
            self.pending.extend(block);
        } else {
            self.pending.extend(lzma_decompress(&block, decompressed)?);
        }
        self.done = decompressed != self.chunk_size;
        Ok(())
    }
}

impl<R: Read> Read for Pbzx<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        while self.pending.is_empty() && !self.done {
            self.next_chunk().map_err(io::Error::other)?;
        }
        let n = self.pending.len().min(buf.len());
        for (slot, byte) in buf[..n].iter_mut().zip(self.pending.drain(..n)) {
            *slot = byte;
        }
        Ok(n)
    }
}

/// Decompress one `pbzx` chunk, which must yield `expected` bytes.
///
/// `pbzx` carries two shapes of LZMA data, and liblzma's auto-detection - what
/// `xip --extract` uses - accepts both: a modern `.xz` stream, which is what
/// Apple's installers hold, and xar's older framing of the `.xz` magic minus
/// one byte over a raw `.lzma` header. The signature tells them apart.
fn lzma_decompress(segment: &[u8], expected: u64) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    // One stream per chunk, no limit on the decoder's dictionary. Each decoder
    // reads the header of its own format, so both are handed their magic: the
    // `.lzma` decoder takes none, so xar's framing is stripped down to its
    // 13-byte header first.
    let mut reader: Box<dyn Read + '_> = if segment.starts_with(&XZ_MAGIC) {
        Box::new(XzReader::new_mem_limit(segment, false, u32::MAX))
    } else if let Some(header) = segment.strip_prefix(&LZMA_MAGIC[..]) {
        Box::new(
            LzmaReader::new_mem_limit(header, u32::MAX, None)
                .map_err(|e| Error::msg(format!("corrupt .xip archive: {e}")))?,
        )
    } else {
        return Err(Error::msg(
            "corrupt .xip archive: a pbzx chunk is not an LZMA stream",
        ));
    };
    reader
        .read_to_end(&mut out)
        .map_err(|e| Error::msg(format!("corrupt .xip archive: {e}")))?;
    if out.len() as u64 != expected {
        return Err(Error::msg(format!(
            "corrupt .xip archive: a pbzx chunk decompressed to {} of {expected} bytes",
            out.len()
        )));
    }
    Ok(out)
}

/// Unpack the `cpio` stream the chunks spell into `out_dir`.
///
/// The archive stores directories before the files inside them, so members are
/// written in the order they arrive; a file's contents are streamed to disk
/// rather than buffered, because Xcode ships multi-gigabyte files.
/// Write the archive's members under `out_dir`. `wanted` names the regular
/// files to write; directories and links are always written, so the wanted
/// files stand in a tree that makes sense. An unwanted member's bytes are
/// streamed past, never written: importing one platform's SDKs from a 10 GB
/// Xcode writes its own gigabytes to the disk, not the archive's.
fn read_archive<R: Read>(
    stream: &mut R,
    out_dir: &Path,
    wanted: &dyn Fn(&str) -> bool,
    names: &mut Vec<String>,
) -> Result<()> {
    // The first member to use an inode writes the file; the members that
    // repeat it link to it, and carry their own copy of its data.
    let mut inodes: HashMap<(usize, usize), PathBuf> = HashMap::new();
    let mut header = [0u8; CPIO_HEADER];

    loop {
        match stream.read_exact(&mut header) {
            // A stream that ends where a header should be was cut short, so it
            // never reached the trailer: stop with what was written.
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
            r => r?,
        }
        if &header[..CPIO_MAGIC.len()] != CPIO_MAGIC {
            return Err(Error::msg(
                "corrupt .xip archive: expected a cpio (070707) member",
            ));
        }
        let dev = octal(&header[6..12])?;
        let ino = octal(&header[12..18])?;
        let mode = octal(&header[18..24])? as u32;
        let namesize = octal(&header[59..65])?;
        let filesize = octal(&header[65..76])? as u64;

        let mut raw = vec![0u8; namesize];
        stream
            .read_exact(&mut raw)
            .map_err(|_| Error::msg("corrupt .xip archive: a cpio name is truncated"))?;
        // Names are NUL terminated, and the padding the format allows Xcode's
        // archives away: members follow immediately.
        let Some((last, name)) = raw.split_last() else {
            return Err(Error::msg("corrupt .xip archive: a cpio name is empty"));
        };
        if *last != 0 {
            return Err(Error::msg(
                "corrupt .xip archive: a cpio name is not terminated",
            ));
        }
        // An older archive spells every member with a leading `./`, which the
        // destination join and the caller's prefix tests read as part of the name.
        let decoded = String::from_utf8_lossy(name);
        let name = decoded.strip_prefix("./").unwrap_or(&decoded).to_owned();
        if name == "TRAILER!!!" {
            break;
        }
        // The archive's own root entry describes the directory we were given.
        if name == "." {
            continue;
        }

        let dest = destination(out_dir, &name)?;
        let kind = mode & S_IFMT;
        // A file the caller does not want is streamed past. Directories and
        // links answer any caller, so a wanted file stands in a tree that
        // makes sense; a skipped file's inode goes unregistered, and a later
        // member wanting that inode writes its own copy of the data.
        if kind == S_IFREG && !wanted(&name) {
            io::copy(&mut stream.take(filesize), &mut io::sink())?;
            continue;
        }
        // A hard link shares the data of the member that first used its inode.
        // Xcode.app links one copy of a framework into several platforms, so
        // copying these would triple the size of an SDK.
        if let Some(original) = inodes.get(&(dev, ino)) {
            // Every member carries its own copy of the data, a repeated inode
            // included, so its bytes have to be consumed even when the name
            // only gains a link; skipping them desynchronises every header
            // that follows.
            io::copy(&mut stream.take(filesize), &mut io::sink())?;
            // A path named twice by one inode is already the data this member
            // describes, so there is nothing left to write.
            if original != &dest {
                clear(&dest)?;
                fs::hard_link(original, &dest)?;
            }
            names.push(name);
            continue;
        }
        if kind != S_IFDIR {
            inodes.insert((dev, ino), dest.clone());
        }
        create_parents(&dest)?;
        match kind {
            S_IFDIR => fs::create_dir_all(&dest)?,
            S_IFLNK => {
                let mut target = vec![0u8; filesize as usize];
                stream
                    .read_exact(&mut target)
                    .map_err(|_| Error::msg("corrupt .xip archive: a link target is truncated"))?;
                let target = String::from_utf8_lossy(&target).into_owned();
                clear(&dest)?;
                std::os::unix::fs::symlink(&target, &dest)?;
            }
            S_IFREG => {
                // A path named twice by two members is written twice, and the
                // first copy's mode — SDK headers are read-only — refuses the
                // second, so the file is made new.
                clear(&dest)?;
                let mut file = fs::File::create(&dest)?;
                io::copy(&mut stream.take(filesize), &mut file)?;
            }
            _ => {
                // Devices, sockets and fifos mean nothing on this host, so drop
                // their bytes and keep reading the archive.
                io::copy(&mut stream.take(filesize), &mut io::sink())?;
                continue;
            }
        }
        // A directory keeps its owner's write bit for the length of the read:
        // the tree is built as it streams, and an archive names a directory
        // read-only long before the members that live inside it.
        set_mode(&dest, if kind == S_IFDIR { mode | 0o700 } else { mode });
        names.push(name);
    }
    Ok(())
}

/// Drop what already occupies `path`: a link refuses a name that is taken, and
/// the archive can name one path twice. Files are created by truncating and
/// directories idempotently, so only links need this.
fn clear(path: &Path) -> Result<()> {
    if path.symlink_metadata().is_ok_and(|m| !m.is_dir()) {
        fs::remove_file(path)?;
    }
    Ok(())
}

/// The mode an archive member carries. Not the umask's, because Xcode's
/// toolchain binaries have to keep their executable bit.
fn set_mode(path: &Path, mode: u32) {
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode & 0o777));
    if mode & S_ISVTX != 0 {
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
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
                    "corrupt .xip archive: '{name}' escapes the output directory"
                )));
            }
        }
    }
    Ok(dest)
}

/// An archive can name a file before naming its directory, so make the parents.
fn create_parents(dest: &Path) -> Result<()> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    Ok(())
}

/// A cpio octal field: zero-padded ASCII digits, base 8.
fn octal(field: &[u8]) -> Result<usize> {
    let text = std::str::from_utf8(field)
        .map_err(|_| Error::msg("corrupt .xip archive: a cpio field is not ASCII"))?;
    usize::from_str_radix(text.trim(), 8)
        .map_err(|_| Error::msg("corrupt .xip archive: a cpio field is not octal"))
}

/// Bytes consumed from the archive, reported as the archive is read.
struct Metered<R, F: FnMut(u64, u64)> {
    inner: R,
    total: u64,
    done: u64,
    on_progress: F,
}

impl<R, F: FnMut(u64, u64)> Metered<R, F> {
    fn new(inner: R, total: u64, on_progress: F) -> Self {
        Self {
            inner,
            total,
            done: 0,
            on_progress,
        }
    }

    /// Whole percent read so far, `0` for an archive of no size.
    fn percent(&self) -> u64 {
        self.done
            .checked_mul(100)
            .and_then(|n| n.checked_div(self.total))
            .unwrap_or(100)
    }
}

impl<R: Read, F: FnMut(u64, u64)> Read for Metered<R, F> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let before = self.percent();
        let n = self.inner.read(buf)?;
        self.done += n as u64;
        // Progress is for a terminal, so report a change of percent and not the
        // thousands of buffers in between.
        if n > 0 && self.percent() != before {
            (self.on_progress)(self.done.min(self.total), self.total);
        }
        Ok(n)
    }
}

fn read_u16<R: Read>(reader: &mut R) -> Result<u16> {
    let mut bytes = [0u8; 2];
    reader.read_exact(&mut bytes)?;
    Ok(u16::from_be_bytes(bytes))
}

fn read_u32<R: Read>(reader: &mut R) -> Result<u32> {
    let mut bytes = [0u8; 4];
    reader.read_exact(&mut bytes)?;
    Ok(u32::from_be_bytes(bytes))
}

fn read_u64<R: Read>(reader: &mut R) -> Result<u64> {
    let mut bytes = [0u8; 8];
    reader.read_exact(&mut bytes)?;
    Ok(u64::from_be_bytes(bytes))
}

/// A big-endian 8-byte integer, or `None` at a clean end of stream. A field of
/// zeroes is how a `pbzx` stream ends.
fn read_u64_opt<R: Read>(reader: &mut R) -> Result<Option<u64>> {
    let mut bytes = [0u8; 8];
    let mut read = 0;
    while read < bytes.len() {
        match reader.read(&mut bytes[read..]) {
            Ok(0) => break,
            Ok(n) => read += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.into()),
        }
    }
    if read == 0 || bytes == [0u8; 8] {
        return Ok(None);
    }
    if read < bytes.len() {
        return Err(Error::msg(
            "corrupt .xip archive: a pbzx chunk header is truncated",
        ));
    }
    Ok(Some(u64::from_be_bytes(bytes)))
}

/// Consuming `n` bytes, failing when the archive cannot supply them.
fn skip<R: Read>(reader: &mut R, n: u64) -> Result<()> {
    let copied = io::copy(&mut reader.take(n), &mut io::sink())?;
    if copied != n {
        return Err(Error::msg("not a .xip archive: the file is truncated"));
    }
    Ok(())
}
