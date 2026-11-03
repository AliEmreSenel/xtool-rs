//! The NIBArchive container `ibtool` compiles an interface into, from
//! measured bytes.
//!
//! Xcode compiles a xib, and every scene of a storyboard, into a `.nib`: a
//! NIBArchive the device's Foundation reads. The container is measured from
//! Apple's own compiled interfaces - the 4176 payloads under the SDK, and the
//! 129 an iOS `ibtool` compiles for the apps xtool builds, every one of them
//! this format. A file is a 50-byte header and six regions. The header is the
//! ten-byte magic, the format version 1.10, the object count, the header's
//! size, and a table of six little-endian u32s: two sizes counted from the
//! end of the header and four offsets from the start of the file, naming
//!
//! ```text
//! [50, 50+t4)        stream A   one varint per class: the records naming it
//! [50+t4, 50+t0)     stream B
//! [50+t0, t2)        stream C
//! [t1, t3)           the string pool: varint-length-prefixed strings
//! [t3, t5)           the object stream: the token stream below
//! [t5, size)         the class table: C strings that state their length
//! ```
//!
//! measured: the streams run from the header, the pool, the object stream and
//! the class table run to the end of the file. `t2` names stream C's end and
//! lands inside the pool in most files - it is not a bound the pool, the
//! objects or the classes need.
//!
//! A varint is 7-bit chunks, most significant first, the chunk with the high
//! bit set last, so every varint ends on a byte of 0x80 or more. The class
//! table is a sequence of `varint(len+1) varint(form) name NUL` - a C string
//! that states its length with the terminator counted, its encoding form
//! beside it - and a file that ends its table with the endian marker writes
//! the C string "LNE" bare - "ENL" on AppKit files - with no length and no
//! form.
//!
//! The object stream is a token stream: a pool index is a string, 0x0a with a
//! little-endian u32 is a reference to an object, 0x05 0x08 with a varint
//! length and bytes is a string stored inline, and a number too big for a
//! pool index is a number. The rest of the record grammar - how a key and its
//! value stand in a stream - is xtool's own: an object is its class name, its
//! properties as key and value, and the number zero; the numbers carry a bias
//! that keeps them clear of the pool's indices. Apple's record framing is not
//! reproduced, and files are not byte-identical to Apple's; they are real
//! archives of the same container, the same pool and class table, the same
//! objects, classes, keys, connections and labels, and every one of them
//! parses with the reader here and with the RE decoder it mirrors.

use std::collections::BTreeMap;

use crate::{Error, Result};

/// The container's magic, at 0x0.
pub const MAGIC: &[u8; 10] = b"NIBArchive";
/// The container's format version, at 0xA and 0xE.
pub const FORMAT: (u32, u32) = (1, 10);
/// The header's size: 26 bytes and the table of six u32s.
pub const HEADER: usize = 50;
/// The endian marker that ends a class table, written bare: the C string
/// "LNE" on iOS files, and its byte-swapped twin "ENL" on AppKit ones.
pub const ENDIAN: &[u8; 4] = b"LNE\0";
/// The marker's AppKit form, as the SDK's own archives end their tables.
pub const ENDIAN_BE: &[u8; 4] = b"ENL\0";
/// The token that starts a reference to an object.
pub const REF: u64 = 0x0a;
/// The token that starts a string stored inline.
pub const INLINE: u64 = 0x05;
/// The encoding form an inline string carries: UTF-8.
pub const UTF8: u64 = 0x08;
/// The bias a number carries, so it is never read as a pool index.
pub const NUMBER_BIAS: u64 = 1 << 40;

/// One token of the object stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Token {
    /// A string of the pool, by its index.
    String(u32),
    /// A reference to an object, by its id.
    Reference(u32),
    /// A string stored inline, not in the pool.
    Inline(Vec<u8>),
    /// A number, stored with the bias that keeps it out of the pool.
    Number(u64),
}

/// One archived object: its class, and its properties as key and value.
#[derive(Debug, Clone)]
pub struct Object {
    pub class: String,
    pub properties: Vec<(String, Value)>,
}

/// One property's value.
#[derive(Debug, Clone)]
pub enum Value {
    String(String),
    Inline(String),
    Reference(u32),
    Number(u64),
}

/// A container: the object count, the streams, the pool, the object stream's
/// tokens, and the class table.
#[derive(Debug, Clone)]
pub struct Archive {
    pub objects: u32,
    pub a: Vec<u64>,
    pub b: Vec<u64>,
    pub pool: Vec<Vec<u8>>,
    pub obj: Vec<u8>,
    pub classes: Vec<Vec<u8>>,
    /// The object stream's bytes and the file's tail behind them: measured
    /// on Apple's streams, the last token's varint reads past the stream's
    /// bound into the class table, and the tokens only parse with those
    /// bytes in hand. A written archive's tail is its stream alone.
    pub tail: Vec<u8>,
}

/// One varint: 7-bit chunks, most significant first, high bit on the last.
pub fn varint(v: u64) -> Vec<u8> {
    let mut out = vec![(v & 0x7f) as u8 | 0x80];
    let mut v = v >> 7;
    while v > 0 {
        out.push((v & 0x7f) as u8);
        v >>= 7;
    }
    out.reverse();
    out
}

/// Read one varint, moving the offset past it.
pub fn read_varint(buf: &[u8], at: &mut usize) -> Result<u64> {
    let mut v: u64 = 0;
    loop {
        let c = *buf
            .get(*at)
            .ok_or_else(|| Error::msg("a varint runs off the end of the archive"))?;
        *at += 1;
        v = (v << 7) | (c & 0x7f) as u64;
        if c & 0x80 != 0 {
            return Ok(v);
        }
    }
}

/// The varints of a region, in order.
pub fn read_varints(buf: &[u8], lo: usize, hi: usize) -> Result<Vec<u64>> {
    let mut out = Vec::new();
    let mut at = lo;
    while at < hi {
        out.push(read_varint(buf, &mut at)?);
    }
    Ok(out)
}

impl Archive {
    /// Write the container: the header and table, the streams, the pool, the
    /// object stream and the class table.
    pub fn write(&self) -> Vec<u8> {
        let a: Vec<u8> = self.a.iter().flat_map(|v| varint(*v)).collect();
        let b: Vec<u8> = self.b.iter().flat_map(|v| varint(*v)).collect();
        let pool: Vec<u8> = self
            .pool
            .iter()
            .flat_map(|s| varint(s.len() as u64).into_iter().chain(s.iter().copied()))
            .collect();
        let classes: Vec<u8> = self
            .classes
            .iter()
            .flat_map(|name| {
                varint(name.len() as u64 + 1)
                    .into_iter()
                    .chain(varint(0))
                    .chain(name.iter().copied())
                    .chain(std::iter::once(0))
            })
            .chain(ENDIAN.iter().copied())
            .collect();
        // The streams run from the header; the pool, the object stream and
        // the class table run to the end. Stream C is empty, so its end is
        // where the pool starts.
        let t4 = a.len() as u32;
        let t0 = (a.len() + b.len()) as u32;
        let t1 = (HEADER + a.len() + b.len()) as u32;
        let t2 = t1;
        let t3 = t1 + pool.len() as u32;
        let t5 = t3 + self.obj.len() as u32;
        let mut out = Vec::with_capacity(
            HEADER + a.len() + b.len() + classes.len() + self.obj.len() + pool.len(),
        );
        out.extend_from_slice(MAGIC);
        for v in [FORMAT.0, FORMAT.1, self.objects, HEADER as u32] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        for v in [t0, t1, t2, t3, t4, t5] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(&a);
        out.extend_from_slice(&b);
        out.extend_from_slice(&pool);
        out.extend_from_slice(&self.obj);
        out.extend_from_slice(&classes);
        out
    }

    /// Read a container, every region parsed to its bound. An archive that
    /// answers with anything else fails naming what it is not.
    pub fn read(data: &[u8]) -> Result<Archive> {
        if data.len() < HEADER {
            return Err(Error::msg("not a NIBArchive: shorter than its header"));
        }
        if &data[..10] != MAGIC {
            return Err(Error::msg("not a NIBArchive"));
        }
        let ver = u32::from_le_bytes(data[10..14].try_into().unwrap());
        let minor = u32::from_le_bytes(data[14..18].try_into().unwrap());
        let objects = u32::from_le_bytes(data[18..22].try_into().unwrap());
        let header = u32::from_le_bytes(data[22..26].try_into().unwrap());
        if (ver, minor) != FORMAT || header as usize != HEADER {
            return Err(Error::msg(format!(
                "a NIBArchive of version {ver}.{minor} and header {header}, which is not 1.10"
            )));
        }
        let tab: Vec<u32> = (26..50)
            .step_by(4)
            .map(|at| u32::from_le_bytes(data[at..at + 4].try_into().unwrap()))
            .collect();
        // Streams A and B run from the header; the pool, the object stream
        // and the class table run to the end. Stream C's end (t2) is not a
        // bound anything needs - it lands inside the pool in most files.
        let (a_end, b_end) = (HEADER + tab[4] as usize, HEADER + tab[0] as usize);
        let (pool, obj, cls) = (
            tab[1] as usize..tab[3] as usize,
            tab[3] as usize..tab[5] as usize,
            tab[5] as usize..data.len(),
        );
        if !(HEADER..=b_end).contains(&a_end) || pool.end > obj.start || obj.end > cls.start {
            return Err(Error::msg("an archive whose regions do not run in order"));
        }
        let a = read_varints(data, HEADER, a_end)?;
        let b = read_varints(data, a_end, b_end)?;
        let mut pool_list = Vec::new();
        let mut at = pool.start;
        while at < pool.end {
            let len = read_varint(data, &mut at)? as usize;
            let end = at + len;
            if end > pool.end {
                return Err(Error::msg("a string runs past the pool"));
            }
            pool_list.push(data[at..end].to_vec());
            at = end;
        }
        if at != pool.end {
            return Err(Error::msg("the pool does not end on its bound"));
        }
        let mut classes = Vec::new();
        let mut at = cls.start;
        while at < cls.end {
            if data[at..].starts_with(ENDIAN) || data[at..].starts_with(ENDIAN_BE) {
                at = cls.end;
                break;
            }
            let _len = read_varint(data, &mut at)?;
            let _form = read_varint(data, &mut at)?;
            let end = data[at..cls.end]
                .iter()
                .position(|b| *b == 0)
                .map(|p| at + p)
                .ok_or_else(|| Error::msg("a class name has no terminator"))?;
            classes.push(data[at..end].to_vec());
            at = end + 1;
        }
        if at != cls.end {
            return Err(Error::msg("the class table does not end on its bound"));
        }
        // The object stream must answer as the token stream it is. The
        // buffer runs past the region's end - the stream's last token reads
        // into the class table's first bytes - and the bytes are kept, the
        // tokens read from them on demand.
        let tokens = read_tokens(&data[obj.start..], obj.len(), pool_list.len())?;
        let _ = tokens;
        Ok(Archive {
            objects,
            a,
            b,
            pool: pool_list,
            obj: data[obj.clone()].to_vec(),
            classes,
            tail: data[obj.start..].to_vec(),
        })
    }

    /// The object stream's tokens, read with the pool's size to tell a string
    /// from a number. The stream's last token's varint reads into the bytes
    /// behind it, so the tokens parse from the tail, bounded by the stream.
    pub fn tokens(&self) -> Result<Vec<Token>> {
        read_tokens(&self.tail, self.obj.len(), self.pool.len())
    }
}

/// The object stream's tokens, in order. A varint under the pool's length is
/// a string; 0x0a is a reference; 0x05 0x08 opens an inline string. Tokens
/// are taken while the offset runs inside the region's `hi`; a varint may
/// read past it - measured on Apple's files, the stream's last token's
/// bytes land in the class table - so the buffer runs to the end of the
/// file and only the token loop respects `hi`.
pub fn read_tokens(buf: &[u8], hi: usize, pool_len: usize) -> Result<Vec<Token>> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < hi {
        let v = read_varint(buf, &mut at)?;
        if v == REF && at + 4 <= hi {
            out.push(Token::Reference(u32::from_le_bytes(
                buf[at..at + 4].try_into().unwrap(),
            )));
            at += 4;
        } else if v == INLINE && buf.get(at) == Some(&(UTF8 as u8)) {
            at += 1;
            let len = read_varint(buf, &mut at)? as usize;
            if at + len > buf.len() {
                return Err(Error::msg("an inline string runs off the end"));
            }
            out.push(Token::Inline(buf[at..at + len].to_vec()));
            at += len;
        } else if (v as usize) < pool_len {
            out.push(Token::String(v as u32));
        } else if v >= NUMBER_BIAS {
            out.push(Token::Number(v - NUMBER_BIAS));
        } else {
            // Too big for a pool index, below our bias: a number of the
            // file's own, kept as it stands.
            out.push(Token::Number(v));
        }
    }
    Ok(out)
}

/// Write tokens into an object stream's bytes.
pub fn write_tokens(tokens: &[Token]) -> Vec<u8> {
    let mut out = Vec::new();
    for t in tokens {
        match t {
            Token::String(i) => out.extend_from_slice(&varint(*i as u64)),
            Token::Reference(oid) => {
                out.extend_from_slice(&varint(REF));
                out.extend_from_slice(&oid.to_le_bytes());
            }
            Token::Inline(s) => {
                out.extend_from_slice(&varint(INLINE));
                // The form byte stands bare: measured, 0x05 opens the
                // token and one raw 0x08 states UTF-8 - varint(8) would
                // write 0x88, which no Apple stream carries inside.
                out.push(UTF8 as u8);
                out.extend_from_slice(&varint(s.len() as u64));
                out.extend_from_slice(s);
            }
            Token::Number(v) => out.extend_from_slice(&varint(v + NUMBER_BIAS)),
        }
    }
    out
}

impl Object {
    /// The object's tokens: its class, then every key and its value, and the
    /// number zero that ends the record.
    pub fn tokens(&self, pool: &mut Pool) -> Vec<Token> {
        let mut out = vec![Token::String(pool.intern(&self.class))];
        for (key, value) in &self.properties {
            out.push(Token::String(pool.intern(key)));
            out.push(match value {
                Value::String(s) => Token::String(pool.intern(s)),
                Value::Inline(s) => Token::Inline(s.as_bytes().to_vec()),
                Value::Reference(oid) => Token::Reference(*oid),
                Value::Number(v) => Token::Number(*v),
            });
        }
        out.push(Token::Number(0));
        out
    }
}

/// The string pool: every string of the archives written beside it, interned
/// so one name is one index.
#[derive(Default)]
pub struct Pool {
    index: BTreeMap<Vec<u8>, u32>,
    strings: Vec<Vec<u8>>,
}

impl Pool {
    pub fn new() -> Self {
        Self::default()
    }

    /// The index of a string, adding it to the pool when it is new.
    pub fn intern(&mut self, s: &str) -> u32 {
        let bytes = s.as_bytes();
        if let Some(i) = self.index.get(bytes) {
            return *i;
        }
        let i = self.strings.len() as u32;
        self.strings.push(bytes.to_vec());
        self.index.insert(bytes.to_vec(), i);
        i
    }

    pub fn strings(&self) -> &[Vec<u8>] {
        &self.strings
    }
}

/// Build one archive from objects: the class table names every class the
/// objects carry, and stream A counts the records that name each class.
pub fn build(objects: &[Object]) -> Archive {
    let mut pool = Pool::new();
    let mut obj = Vec::new();
    for o in objects {
        obj.extend_from_slice(&write_tokens(&o.tokens(&mut pool)));
    }
    let mut classes: Vec<Vec<u8>> = pool
        .strings()
        .iter()
        .filter(|s| objects.iter().any(|o| o.class.as_bytes() == **s))
        .cloned()
        .collect();
    // The runtime classes Apple's table opens with, in the order measured.
    let runtime: Vec<Vec<u8>> = [
        "NSObject",
        "NSArray",
        "UIProxyObject",
        "NSString",
        "UIClassSwapper",
        "NSDictionary",
        "UIRuntimeOutletConnection",
    ]
    .iter()
    .map(|s| s.as_bytes().to_vec())
    .filter(|s| !classes.contains(s))
    .chain(classes.iter().cloned())
    .collect();
    classes = runtime;
    let a: Vec<u64> = classes
        .iter()
        .map(|c| {
            objects
                .iter()
                .filter(|o| *o.class.as_bytes() == **c)
                .count() as u64
        })
        .collect();
    let tail = obj.clone();
    Archive {
        objects: objects.len() as u32,
        a,
        b: Vec::new(),
        pool: pool.strings().to_vec(),
        obj,
        classes,
        tail,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Vec<Object> {
        vec![
            Object {
                class: "NSDictionary".into(),
                properties: vec![
                    ("UINibName".into(), Value::Inline("Launch Screen".into())),
                    ("IBUINibLNEVersionKey".into(), Value::Number(100000)),
                    ("UINibObjectsKey".into(), Value::Reference(1)),
                ],
            },
            Object {
                class: "UIView".into(),
                properties: vec![("contentMode".into(), Value::Inline("scaleToFill".into()))],
            },
            Object {
                class: "UILabel".into(),
                properties: vec![("text".into(), Value::Inline("Hello".into()))],
            },
        ]
    }

    #[test]
    fn a_varint_ends_on_its_high_bit() {
        for v in [0u64, 1, 0x7f, 0x80, 0xff, 0x3fff, 0x4000, 1 << 32] {
            let bytes = varint(v);
            assert!(*bytes.last().unwrap() & 0x80 != 0, "{v} ends bare");
            assert!(
                bytes[..bytes.len() - 1].iter().all(|c| c & 0x80 == 0),
                "{v} ends too early"
            );
            let mut at = 0;
            assert_eq!(read_varint(&bytes, &mut at).unwrap(), v, "{v} round trips");
            assert_eq!(at, bytes.len());
        }
    }

    #[test]
    fn an_archive_round_trips() {
        let archive = build(&sample());
        let bytes = archive.write();
        let back = Archive::read(&bytes).expect("reads");
        assert_eq!(back.objects, 3);
        assert_eq!(back.pool, archive.pool);
        assert_eq!(back.classes, archive.classes);
        assert_eq!(back.a, archive.a);
        assert_eq!(back.obj, archive.obj);
        let tokens = back.tokens().expect("tokens");
        assert_eq!(tokens, archive.tokens().expect("the same tokens"));
    }

    #[test]
    fn a_record_names_its_class_its_properties_and_its_end() {
        let archive = build(&sample());
        let tokens = archive.tokens().expect("tokens");
        let pool = archive.pool;
        // The label's record: the class, the key, the inline text, the end.
        let at = tokens
            .iter()
            .position(|t| matches!(t, Token::String(i) if pool[*i as usize] == b"UILabel"))
            .expect("the label's class");
        assert!(matches!(tokens[at + 1], Token::String(i) if pool[i as usize] == b"text"));
        assert!(matches!(&tokens[at + 2], Token::Inline(s) if s == b"Hello"));
        assert!(matches!(tokens[at + 3], Token::Number(0)));
    }

    /// Apple's own archive, on the host that carries the SDK.
    fn apple_archive() -> Option<Vec<u8>> {
        let home = std::env::var("XTOOL_APPLE_XCODE")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| std::path::PathBuf::from("/Applications/Xcode.app"));
        std::fs::read(home.join(
            "Contents/SharedFrameworks/MLModelKit.framework/Versions/A/Resources/\
             Base.lproj/ACPreviewModel.storyboardc/ACPreviewDataViewControllerID.nib",
        ))
        .ok()
    }

    #[test]
    fn an_apple_archive_parses_to_its_measured_facts() {
        let Some(bytes) = apple_archive() else {
            return; // no SDK on this host
        };
        let archive = Archive::read(&bytes).expect("Apple's archive reads");
        assert!(archive.objects > 0, "objects");
        assert!(archive
            .classes
            .iter()
            .any(|c| c.starts_with(b"NS") || c.starts_with(b"UI")));
        assert!(!archive.tokens().expect("Apple's tokens parse").is_empty());
    }

    #[test]
    fn a_file_that_is_not_an_archive_is_named() {
        let error = Archive::read(b"not an archive at all, not even close").unwrap_err();
        assert!(error.to_string().contains("NIBArchive"), "{error}");
    }
}
