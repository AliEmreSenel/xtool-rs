//! Fixtures shared by the SDK and installer tests: miniature Xcode trees, and
//! writers for the formats an installer archive is built from.
//!
//! The archive writers mirror what Xcode's installer ships, as `libunxip` reads
//! it: a `xar` archive whose `Content` file is a `pbzx` stream whose chunks
//! spell a `cpio` archive in the POSIX ASCII (`070707`) format, unpadded.

#![allow(dead_code)]

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use flate2::write::ZlibEncoder;
use flate2::Compression;
use lzma_rust2::{LzmaOptions, LzmaWriter, XzOptions, XzWriter};

pub fn touch(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

pub fn xml_plist(entries: &[(&str, &str)]) -> Vec<u8> {
    let body = entries
        .iter()
        .map(|(k, v)| format!("<key>{k}</key><string>{v}</string>"))
        .collect::<String>();
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n<dict>\n{body}\n</dict>\n</plist>\n"
    )
    .into_bytes()
}

/// A miniature Xcode: the toolchain libraries, three platforms with a versioned
/// SDK (and the unversioned symlink Xcode ships), plus files the SDK must drop.
pub fn fake_xcode(root: &Path) -> PathBuf {
    let app = root.join("Xcode.app");
    touch(&app.join("Contents/Info.plist"), "<plist/>");
    touch(&app.join("Contents/version.plist"), "<plist/>");

    let lib = app.join("Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib");
    touch(&lib.join("swift/README.txt"), "swift libs");
    touch(&lib.join("swift_static/README.txt"), "static libs");
    touch(&lib.join("clang/README.txt"), "clang libs");
    // Replaced with the host's clang resource dir at install time.
    touch(&lib.join("swift/clang/include/float.h"), "intrinsics");
    // Dropped: prebuilt modules at the depth the builder excludes.
    touch(
        &lib.join("swift/macosx/arm64/prebuilt-modules/Swift.swiftmodule/module.swiftinterface"),
        "huge",
    );
    touch(
        &app.join("Contents/Developer/Extra/README.txt"),
        "not wanted",
    );
    touch(&app.join("Contents/Developer/usr/bin/clang"), "not wanted");

    for (platform, prefix) in [
        ("iPhoneOS", "iPhoneOS"),
        ("MacOSX", "MacOSX"),
        ("iPhoneSimulator", "iPhoneSimulator"),
    ] {
        let dir = app.join(format!("Contents/Developer/Platforms/{platform}.platform"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("Info.plist"),
            xml_plist(&[("DeveloperName", platform)]),
        )
        .unwrap();
        let sdks = dir.join("Developer/SDKs");
        std::fs::create_dir_all(&sdks).unwrap();
        let versioned = format!("{prefix}18.2.sdk");
        touch(&sdks.join(&versioned).join("SDKSettings.plist"), "settings");
        touch(
            &sdks
                .join(&versioned)
                .join("System/Library/Frameworks/README"),
            "frameworks",
        );
        std::os::unix::fs::symlink(&versioned, sdks.join(format!("{platform}.sdk"))).unwrap();
        // MacOSX's Ruby.framework links into itself: `Headers` links into
        // `Versions`, and inside the headers a link names its own directory, so
        // a copy that follows links walks a chain that never ends.
        if platform == "MacOSX" {
            let ruby = sdks
                .join(&versioned)
                .join("System/Library/Frameworks/Ruby.framework");
            touch(&ruby.join("Versions/2.6/Headers/ruby.h"), "ruby.h");
            touch(&ruby.join("Versions/2.6/Headers/ruby/st.h"), "st.h");
            std::os::unix::fs::symlink(".", ruby.join("Versions/2.6/Headers/ruby/ruby")).unwrap();
            std::os::unix::fs::symlink("2.6", ruby.join("Versions/Current")).unwrap();
            std::os::unix::fs::symlink("Versions/Current/Headers", ruby.join("Headers")).unwrap();
        }
        touch(
            &dir.join("Developer/Library/Frameworks/README"),
            "platform frameworks",
        );
        touch(
            &dir.join("Developer/Library/PrivateFrameworks/README"),
            "private",
        );
        touch(&dir.join("Developer/usr/lib/libx.a"), "lib");
        // Xcode 27 ships a real plugin server binary and a real `plugins`
        // directory; finalize replaces both with links into the toolset.
        // The directory is the hard case: a directory refuses `unlink`.
        touch(&dir.join("Developer/usr/bin/swift-plugin-server"), "server");
        touch(
            &dir.join("Developer/usr/lib/swift/host/plugins/Macro.swiftmacro"),
            "plugin",
        );
    }
    app
}

/// The clang builtin headers, served from a local directory.
pub fn overrides(clang_headers: &Path) -> xkit::sdk::Overrides {
    xkit::sdk::Overrides {
        lld: None,
        clang_headers: Some(clang_headers.to_path_buf()),
    }
}

/// The builder assembles its toolset from the machine's own tools, so a build
/// needs the Swift toolchain and a Mach-O-capable `lld`. A machine without
/// them skips the tests that build a whole SDK, and gets the linker one found
/// so a build's link can be checked against it.
pub fn machine_can_build(root: &Path) -> Option<PathBuf> {
    if xkit::toolchain::swift_binary().is_err() {
        eprintln!("skipping: no Swift toolchain on PATH");
        return None;
    }
    match xkit::sdk::macho_linker(&xkit::sdk::Overrides::default(), &root.join("ld64-probe")) {
        Ok(lld) => Some(lld),
        Err(error) => {
            eprintln!("skipping: {error}");
            None
        }
    }
}

/// Stand-in clang builtin headers, so a build needs no Swift toolchain.
pub fn fake_clang_headers(root: &Path) -> PathBuf {
    let dir = root.join("clang-headers");
    touch(&dir.join("stdarg.h"), "builtin stdarg");
    dir
}

pub fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

pub fn json(path: &Path) -> serde_json::Value {
    serde_json::from_str(&read(path)).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()))
}

pub fn is_symlink_to(link: &Path, target: &str) -> bool {
    std::fs::symlink_metadata(link).is_ok_and(|m| m.is_symlink())
        && std::fs::read_link(link).unwrap() == Path::new(target)
}

pub fn mode(path: &Path) -> u32 {
    std::fs::symlink_metadata(path).unwrap().mode() & 0o7777
}

// --- installer fixtures ---------------------------------------------------

/// One member of a `cpio` archive.
pub struct Member {
    pub name: String,
    /// `st_mode`, including the file-type bits.
    pub mode: u32,
    pub dev: u64,
    pub ino: u64,
    pub nlink: u64,
    pub data: Vec<u8>,
}

/// The members as a `cpio` (070707) stream, with the trailer. Fields are octal
/// at the widths the format defines, and there is no padding: that is how
/// Xcode's installer writes it, and a reader that skipped padding would land
/// mid-header.
pub fn cpio(members: &[Member]) -> Vec<u8> {
    let mut out = Vec::new();
    for member in members {
        let name = format!("{}\0", member.name);
        out.extend_from_slice(b"070707");
        for field in [
            member.dev,
            member.ino,
            u64::from(member.mode),
            0, // uid
            0, // gid
            member.nlink,
            0, // rdev
        ] {
            out.extend_from_slice(format!("{field:06o}").as_bytes());
        }
        out.extend_from_slice(format!("{:011o}", 0u64).as_bytes()); // mtime
        out.extend_from_slice(format!("{:06o}", name.len()).as_bytes());
        out.extend_from_slice(format!("{:011o}", member.data.len()).as_bytes());
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(&member.data);
    }
    out
}

/// One member, as an archive addresses it.
pub fn member(name: &str, mode: u32, data: &[u8]) -> Member {
    Member {
        name: name.into(),
        mode,
        dev: 0,
        ino: 2,
        nlink: 1,
        data: data.to_vec(),
    }
}

/// The member that ends a `cpio` archive.
pub fn trailer() -> Member {
    Member {
        name: "TRAILER!!!".into(),
        mode: 0,
        dev: 0,
        ino: 0,
        nlink: 1,
        data: Vec::new(),
    }
}

/// The tree as an installer ships it: a `.` root, `./`-prefixed names, and one
/// copy of a hard-linked file's data, at its first member.
pub fn cpio_tree(root: &Path) -> Vec<u8> {
    let name = root.file_name().unwrap().to_string_lossy().into_owned();
    let mut archive = Archive::default();
    archive.dir(".", 0o40755);
    archive.walk(root, Path::new(&name));
    archive.members.push(Member {
        name: "TRAILER!!!".into(),
        mode: 0,
        dev: 0,
        ino: 0,
        nlink: 1,
        data: Vec::new(),
    });
    cpio(&archive.members)
}

/// The tree, with one path named by two members of distinct inodes, the second
/// carrying `data`: the shape an archive has when a path is named twice.
pub fn cpio_tree_named_twice(root: &Path, rel: &str, data: &str) -> Vec<u8> {
    let name = root.file_name().unwrap().to_string_lossy().into_owned();
    let mut archive = Archive::default();
    archive.dir(".", 0o40755);
    archive.walk(root, Path::new(&name));
    archive.members.push(Member {
        name: format!("./{rel}"),
        mode: 0o100644,
        dev: 0,
        ino: 1,
        nlink: 1,
        data: data.as_bytes().to_vec(),
    });
    archive.members.push(Member {
        name: "TRAILER!!!".into(),
        mode: 0,
        dev: 0,
        ino: 0,
        nlink: 1,
        data: Vec::new(),
    });
    cpio(&archive.members)
}

/// Members, plus the archive's own inode numbers for the files they name: the
/// format's fields are six octal digits, so real inode numbers do not fit.
#[derive(Default)]
struct Archive {
    members: Vec<Member>,
    inodes: HashMap<(u64, u64), u64>,
    /// Archive inodes whose contents are stored once already.
    stored: HashSet<u64>,
}

impl Archive {
    /// The number the next member gets: members are numbered from 2.
    fn next_ino(&self) -> u64 {
        self.members.len() as u64 + 2
    }

    fn dir(&mut self, name: &str, mode: u32) {
        let ino = self.next_ino();
        self.members.push(Member {
            name: name.into(),
            mode,
            dev: 0,
            ino,
            nlink: 1,
            data: Vec::new(),
        });
    }

    fn symlink(&mut self, name: &str, target: &Path) {
        let ino = self.next_ino();
        self.members.push(Member {
            name: name.into(),
            mode: 0o120777,
            dev: 0,
            ino,
            nlink: 1,
            data: target.to_string_lossy().into_owned().into_bytes(),
        });
    }

    /// A regular file. Hard links share the inode of the file they name, and an
    /// archive stores the contents once, at the first member to name them.
    fn file(&mut self, path: &Path, name: &str) {
        let meta = std::fs::metadata(path).unwrap();
        let key = (meta.dev(), meta.ino());
        let ino = match self.inodes.get(&key) {
            Some(ino) => *ino,
            None => {
                let ino = self.next_ino();
                self.inodes.insert(key, ino);
                ino
            }
        };
        let data = if self.stored.insert(ino) {
            std::fs::read(path).unwrap()
        } else {
            Vec::new()
        };
        self.members.push(Member {
            name: name.into(),
            mode: meta.mode(),
            dev: 0,
            ino,
            nlink: meta.nlink(),
            data,
        });
    }

    /// `dir` and everything below it, named under `prefix`, parents first.
    fn walk(&mut self, dir: &Path, prefix: &Path) {
        let mut entries = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap())
            .collect::<Vec<_>>();
        // Archive order decides where a hard link's data lands, so make it stable.
        entries.sort_by_key(std::fs::DirEntry::file_name);

        for entry in entries {
            let path = entry.path();
            let rel = prefix.join(entry.file_name());
            let name = format!("./{}", rel.display());
            let link = std::fs::symlink_metadata(&path).unwrap();

            if link.is_dir() {
                self.dir(&name, link.mode());
                self.walk(&path, &rel);
            } else if link.is_symlink() {
                self.symlink(&name, &std::fs::read_link(&path).unwrap());
            } else {
                self.file(&path, &name);
            }
        }
    }
}

/// `payload` as a `pbzx` stream: full-size chunks stored raw, the last one
/// compressed, because a stream ends where a chunk is shorter than the size.
pub fn pbzx(payload: &[u8], chunk_size: usize) -> Vec<u8> {
    assert!(chunk_size > 0);
    // The size the header names must not divide the payload, or the last chunk
    // would read as a full one and the reader would ask for a chunk to come.
    let mut size = chunk_size;
    while !payload.is_empty() && payload.len().is_multiple_of(size) {
        size += 1;
    }

    let mut out = b"pbzx".to_vec();
    out.extend_from_slice(&(size as u64).to_be_bytes());
    let mut rest = payload;
    while rest.len() > size {
        out.extend_from_slice(&(size as u64).to_be_bytes());
        out.extend_from_slice(&(size as u64).to_be_bytes());
        out.extend_from_slice(&rest[..size]);
        rest = &rest[size..];
    }
    let tail = lzma(rest);
    out.extend_from_slice(&(rest.len() as u64).to_be_bytes());
    out.extend_from_slice(&(tail.len() as u64).to_be_bytes());
    out.extend_from_slice(&tail);
    out
}

/// An `.xz` stream: the codec Apple's installers compress their chunks with.
fn xz(data: &[u8]) -> Vec<u8> {
    let mut writer = XzWriter::new(Vec::new(), XzOptions::default()).unwrap();
    writer.write_all(data).unwrap();
    writer.finish().unwrap()
}

/// `payload` as a `pbzx` stream whose every chunk is its own `.xz` stream, which
/// is how a real installer is written. Chunks have to compress, because a chunk
/// as large as the stream's chunk size reads back as a stored one.
pub fn pbzx_xz(payload: &[u8], chunk_size: usize) -> Vec<u8> {
    assert!(chunk_size > 0);
    let mut size = chunk_size;
    while !payload.is_empty() && payload.len().is_multiple_of(size) {
        size += 1;
    }

    let mut out = b"pbzx".to_vec();
    out.extend_from_slice(&(size as u64).to_be_bytes());
    for chunk in payload.chunks(size) {
        let compressed = xz(chunk);
        assert!(
            compressed.len() < size,
            "fixture data must compress: {} bytes became {}",
            chunk.len(),
            compressed.len()
        );
        out.extend_from_slice(&(chunk.len() as u64).to_be_bytes());
        out.extend_from_slice(&(compressed.len() as u64).to_be_bytes());
        out.extend_from_slice(&compressed);
    }
    out
}

/// A `.lzma` member, which is how `pbzx` wraps a compressed chunk.
fn lzma(data: &[u8]) -> Vec<u8> {
    let mut writer =
        LzmaWriter::new_use_header(Vec::new(), &LzmaOptions::default(), Some(data.len() as u64))
            .unwrap();
    writer.write_all(data).unwrap();
    let mut out = vec![0xFD, b'7', b'z', b'X', b'Z'];
    out.extend_from_slice(&writer.finish().unwrap());
    out
}

/// A `xar` archive: a 28-byte header, the zlib table of contents, then the data.
pub fn xar(toc: &str, payload: &[u8]) -> Vec<u8> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(toc.as_bytes()).unwrap();
    let compressed = encoder.finish().unwrap();

    let mut out = Vec::new();
    out.extend_from_slice(b"xar!");
    out.extend_from_slice(&28u16.to_be_bytes()); // header size
    out.extend_from_slice(&1u16.to_be_bytes()); // version
    out.extend_from_slice(&(compressed.len() as u64).to_be_bytes());
    out.extend_from_slice(&(toc.len() as u64).to_be_bytes());
    out.extend_from_slice(&0u32.to_be_bytes()); // no checksum
    out.extend_from_slice(&compressed);
    out.extend_from_slice(payload);
    out
}

/// The table of contents an installer carries: one `Content` file, holding all
/// of `length` bytes from the start of the data area.
pub fn content_toc(length: u64) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<xar>
 <toc>
  <file id="2">
   <name>Content</name>
   <data>
    <length>{length}</length>
    <offset>0</offset>
    <encoding style="pbzx" id="2147484387" offset="0" length="{length}"/>
   </data>
  </file>
 </toc>
</xar>"#
    )
}

/// A whole `.xip` carrying `payload`.
pub fn xip(payload: &[u8]) -> Vec<u8> {
    let stream = pbzx(payload, 4096);
    xar(&content_toc(stream.len() as u64), &stream)
}

/// The table of contents a real installer carries: `Metadata` is listed first,
/// and `Content` is named at an offset into the data area rather than at its
/// start, so a reader has to skip the bytes in front of it.
pub fn installer_toc(metadata: (u64, u64), content: (u64, u64)) -> String {
    let (metadata_offset, metadata_length) = metadata;
    let (content_offset, content_length) = content;
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<xar>
 <toc>
  <file id="2">
   <name>Metadata</name>
   <data>
    <length>{metadata_length}</length>
    <offset>{metadata_offset}</offset>
   </data>
  </file>
  <file id="3">
   <name>Content</name>
   <data>
    <length>{content_length}</length>
    <offset>{content_offset}</offset>
    <encoding style="pbzx" id="2147484387" offset="0" length="{content_length}"/>
   </data>
  </file>
 </toc>
</xar>"#
    )
}

/// A whole `.xip` laid out like an Apple installer: leading bytes that are not
/// the content, `Content` named at its offset behind them, and every chunk a
/// `.xz` stream. This is the shape a real `Xcode_*.xip` has.
pub fn xip_installer(payload: &[u8]) -> Vec<u8> {
    let content = pbzx_xz(payload, 4096);
    let filler = [0u8; 276];
    let metadata = b"<xip-signature/>";
    xar(
        &installer_toc(
            (
                filler.len() as u64 + content.len() as u64,
                metadata.len() as u64,
            ),
            (filler.len() as u64, content.len() as u64),
        ),
        &[&filler[..], &content, metadata].concat(),
    )
}
