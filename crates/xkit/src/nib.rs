//! The NIBArchive container `ibtool` compiles an interface into, from
//! measured bytes.
//!
//! Xcode compiles a xib, and every scene of a storyboard, into a `.nib`: a
//! NIBArchive the device's Foundation reads. The container is measured from
//! Apple's own compiled interfaces - the 4176 payloads under the SDK, and the
//! 129 an iOS `ibtool` compiles for the apps xtool builds, every one of them
//! this format. A file is a 50-byte header and six regions. The header is the
//! ten-byte magic, the format version 1.10, the object count, the header's
//! size, and a table of six little-endian u32s: stream A's size in bytes and
//! the class count - one varint per class - counted from the end of the
//! header, and four offsets from the start of the file, naming
//!
//! ```text
//! [50, t1)           stream A   one varint per class: the records naming it
//! [t1, t1)           stream B   measured empty on every archive
//! [t1, t2)           stream C   measured empty: t2 repeats the pool's start
//! [t1, t3)           the string pool: varint-length-prefixed strings
//! [t3, t5)           the object stream: the token stream below
//! [t5, size)         the class table: C strings that state their length
//! ```
//!
//! measured: stream A runs from the header to the pool, one varint per
//! class, and its varints sum to the object count; the pool, the object
//! stream and the class table run to the end of the file. `t2` names stream
//! C's end and repeats the pool's start - it is not a bound the pool, the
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
//! The object stream is a stream of records, measured on the 24 iOS payloads
//! Apple's ibtool compiled for the apps xtool builds: a record names its
//! class by a pool index, stands its properties as key and value, key and
//! value, and ends on the number zero. A value takes one of four forms. A
//! string is a pool index. A number is a varint biased by 2^40, which keeps
//! it clear of the pool's indices. A reference is a little-endian u32 - the
//! object's id, whose place in the record list is its id - standing behind
//! the pool index of "UINibName": no fixed byte, the index of that key in
//! the file's own pool, measured at 10 on all 24 files, whose pools open
//! with the root object's class and its eleven keys. An inline string stands
//! behind the pool index of "UINibKeyValuePairsKey" - index 5 by the same
//! interning - as a raw 0x08 that states UTF-8, a varint length, and the
//! bytes. The writer interns that standard prefix first, in the measured
//! order, so its markers land at the measured positions; the reader takes
//! the indices from the file's pool, so a stream that interns the keys
//! elsewhere still reads. The class table opens with the classes the encoder
//! always knows - NSString, UIClassSwapper, NSDictionary, NSObject,
//! UIProxyObject, measured at the head of 22 of the 24 files in that order,
//! fixed: a record's class among them stands at its head place - and then
//! names the classes the records carry that the head does not hold, in the
//! pool's order; stream A counts the records per class in the table's order. Every record stream of the 24
//! rebuilds byte for byte from the records this module reads, and every
//! archive this writer emits parses under the same grammar. The AppKit
//! archives under the SDK carry a record encoding of their own inside the
//! same container: the grammar here reads every iOS stream, and AppKit
//! streams parse as tokens, not as records.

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
/// The key whose pool index marks a reference: the object's id, a
/// little-endian u32, stands behind it. Measured at pool index 10 on every
/// iOS archive - where the root object's keys intern it - and read from a
/// file's pool when it interns the key elsewhere.
pub const REF_KEY: &str = "UINibName";
/// The key whose pool index opens a string stored inline, measured at pool
/// index 5 by the same interning.
pub const INLINE_KEY: &str = "UINibKeyValuePairsKey";
/// The measured pool position of [`REF_KEY`].
pub const REF: u64 = 10;
/// The measured pool position of [`INLINE_KEY`].
pub const INLINE: u64 = 5;
/// The encoding form an inline string carries: UTF-8.
pub const UTF8: u64 = 0x08;
/// The bias a number carries, so it is never read as a pool index.
pub const NUMBER_BIAS: u64 = 1 << 40;
/// The pool's measured prefix: the root object's class and its eleven keys,
/// in the order every iOS archive's pool carries them. The markers are pool
/// indices, so this prefix is what puts them at 10 and 5; `build` interns it
/// before any record.
pub const STANDARD_POOL: [&str; 12] = [
    "NSObject",
    "UINibTopLevelObjectsKey",
    "UINibVisibleWindowsKey",
    "UINibConnectionsKey",
    "UINibObjectsKey",
    "UINibKeyValuePairsKey",
    "UINibAccessibilityConfigurationsKey",
    "UINibTraitStorageListsKey",
    "UINibEncoderEmptyKey",
    "UIExternalObjectsTableForViewLoading",
    "UINibName",
    "IBUINibLNEVersionKey",
];
/// The classes the encoder always knows, in the measured order: the class
/// table opens with all five, fixed - a record's class among them stands at
/// its head place - and the records' other classes follow in the pool's
/// order. Measured at the head of 22 of the 24 iOS files; the two older
/// files open with UIProxyObject first and carry UIRuntimeOutletConnection.
pub const STANDARD_CLASSES: [&str; 5] = [
    "NSString",
    "UIClassSwapper",
    "NSDictionary",
    "NSObject",
    "UIProxyObject",
];

/// The stream's markers: the pool's positions of the keys that state a
/// reference and an inline string - 10 and 5 on iOS archives, read from the
/// file's pool when it interns the keys elsewhere, and the measured
/// positions when its pool names them not at all, as AppKit's does not.
fn markers(pool: &[Vec<u8>]) -> (u64, u64) {
    (
        pool.iter()
            .position(|s| s == REF_KEY.as_bytes())
            .map_or(REF, |i| i as u64),
        pool.iter()
            .position(|s| s == INLINE_KEY.as_bytes())
            .map_or(INLINE, |i| i as u64),
    )
}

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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Object {
    pub class: String,
    pub properties: Vec<(String, Value)>,
}

/// One property's value.
#[derive(Debug, Clone, PartialEq, Eq)]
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
        // the class table run to the end. Stream A carries one varint per
        // class, so its varint count is the class count the header names at
        // 42; its bytes are the size it names at 26. Stream C is empty, so
        // its end is where the pool starts.
        let t4 = self.a.len() as u32;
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
        // Stream A is one varint per class and runs from the header to the
        // pool; stream B is measured empty on every archive. The pool, the
        // object stream and the class table run to the end. Stream C's end
        // (t2) repeats the pool's start - it is not a bound anything needs.
        let pool_start = tab[1] as usize;
        let (pool, obj, cls) = (
            pool_start..tab[3] as usize,
            tab[3] as usize..tab[5] as usize,
            tab[5] as usize..data.len(),
        );
        if pool_start < HEADER || pool_start > pool.end || obj.end > cls.start {
            return Err(Error::msg("an archive whose regions do not run in order"));
        }
        let a = read_varints(data, HEADER, pool_start)?;
        let b = Vec::new();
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
        let tokens = read_tokens(&data[obj.start..], obj.len(), &pool_list)?;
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
        read_tokens(&self.tail, self.obj.len(), &self.pool)
    }

    /// The object stream's records, read with the file's own pool: each
    /// record names its class, stands its properties key by key, and ends
    /// on the number zero.
    pub fn records(&self) -> Result<Vec<Object>> {
        read_records(&self.tail, self.obj.len(), &self.pool)
    }
}

/// The object stream's tokens, in order. A varint under the pool's length is
/// a string; 0x0a is a reference; 0x05 0x08 opens an inline string. Tokens
/// are taken while the offset runs inside the region's `hi`; a varint may
/// read past it - measured on Apple's files, the stream's last token's
/// bytes land in the class table - so the buffer runs to the end of the
/// file and only the token loop respects `hi`.
pub fn read_tokens(buf: &[u8], hi: usize, pool: &[Vec<u8>]) -> Result<Vec<Token>> {
    let (ref_at, inline_at) = markers(pool);
    let pool_len = pool.len();
    let mut out = Vec::new();
    let mut at = 0;
    while at < hi {
        let v = read_varint(buf, &mut at)?;
        if v == ref_at && at + 4 <= hi {
            out.push(Token::Reference(u32::from_le_bytes(
                buf[at..at + 4].try_into().unwrap(),
            )));
            at += 4;
        } else if v == inline_at && buf.get(at) == Some(&(UTF8 as u8)) {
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

/// Write tokens into an object stream's bytes, with the pool that gives the
/// markers their indices.
pub fn write_tokens(tokens: &[Token], pool: &[Vec<u8>]) -> Vec<u8> {
    let (ref_at, inline_at) = markers(pool);
    let mut out = Vec::new();
    for t in tokens {
        match t {
            Token::String(i) => out.extend_from_slice(&varint(*i as u64)),
            Token::Reference(oid) => {
                out.extend_from_slice(&varint(ref_at));
                out.extend_from_slice(&oid.to_le_bytes());
            }
            Token::Inline(s) => {
                out.extend_from_slice(&varint(inline_at));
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

/// The object stream's records, in order, under the measured grammar: a
/// record names its class by a pool index, stands its properties as key and
/// value, key and value, and ends on the number zero. A key is a pool index;
/// a value is one of the four measured forms. A stream whose key is not a
/// pool index - an AppKit stream's - fails naming the key, which is how the
/// two grammars are told apart.
pub fn read_records(buf: &[u8], hi: usize, pool: &[Vec<u8>]) -> Result<Vec<Object>> {
    let (ref_at, inline_at) = markers(pool);
    let name = |i: u64, what: &str| -> Result<String> {
        if i >= pool.len() as u64 {
            return Err(Error::msg(format!("a {what} {i} that is not a pool index")));
        }
        String::from_utf8(pool[i as usize].clone())
            .map_err(|_| Error::msg(format!("a {what} that is not UTF-8")))
    };
    let mut out = Vec::new();
    let mut at = 0;
    while at < hi {
        let class = name(read_varint(buf, &mut at)?, "class")?;
        let mut properties = Vec::new();
        loop {
            let key = read_varint(buf, &mut at)?;
            if key == NUMBER_BIAS {
                // The number zero: the record's end.
                break;
            }
            let key = name(key, "key")?;
            let v = read_varint(buf, &mut at)?;
            let value = if v == ref_at {
                if at + 4 > buf.len() {
                    return Err(Error::msg("a reference with no id behind it"));
                }
                let oid = u32::from_le_bytes(buf[at..at + 4].try_into().unwrap());
                at += 4;
                Value::Reference(oid)
            } else if v == inline_at {
                if buf.get(at) != Some(&(UTF8 as u8)) {
                    return Err(Error::msg("an inline string with no UTF-8 form"));
                }
                at += 1;
                let len = read_varint(buf, &mut at)? as usize;
                if at + len > buf.len() {
                    return Err(Error::msg("an inline string runs off the end"));
                }
                let s = String::from_utf8(buf[at..at + len].to_vec())
                    .map_err(|_| Error::msg("an inline string that is not UTF-8"))?;
                at += len;
                Value::Inline(s)
            } else if v >= NUMBER_BIAS {
                Value::Number(v - NUMBER_BIAS)
            } else {
                Value::String(name(v, "string")?)
            };
            properties.push((key, value));
        }
        out.push(Object { class, properties });
    }
    Ok(out)
}

/// Write records as an object stream: the very tokens [`read_records`]
/// reads, through the pool that interns them. `build` writes through this,
/// and every Apple iOS stream measured on this host rebuilds byte for byte
/// from the records read by it.
pub fn write_records(records: &[Object], pool: &mut Pool) -> Vec<u8> {
    let mut out = Vec::new();
    for r in records {
        let tokens = r.tokens(pool);
        out.extend_from_slice(&write_tokens(&tokens, pool.strings()));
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

/// Build one archive from objects: the pool opens with the measured prefix,
/// so the stream's markers land at their measured positions; the class
/// table opens with the standard classes, fixed - a record's class among
/// them stands at its head place - names the records' other classes in the
/// pool's order, and stream A counts the records per class.
pub fn build(objects: &[Object]) -> Archive {
    let mut pool = Pool::new();
    for s in STANDARD_POOL {
        pool.intern(s);
    }
    let mut obj = Vec::new();
    for o in objects {
        obj.extend_from_slice(&write_tokens(&o.tokens(&mut pool), pool.strings()));
    }
    let head: Vec<Vec<u8>> = STANDARD_CLASSES
        .iter()
        .map(|s| s.as_bytes().to_vec())
        .collect();
    let used: Vec<Vec<u8>> = pool
        .strings()
        .iter()
        .filter(|s| !head.contains(s) && objects.iter().any(|o| o.class.as_bytes() == **s))
        .cloned()
        .collect();
    let classes: Vec<Vec<u8>> = head.into_iter().chain(used).collect();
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

    #[test]
    fn the_standard_prefix_lands_the_markers_at_their_measured_positions() {
        let archive = build(&sample());
        let pool = &archive.pool;
        assert_eq!(pool[0], b"NSObject");
        assert_eq!(pool[5], INLINE_KEY.as_bytes());
        assert_eq!(pool[10], REF_KEY.as_bytes());
        assert_eq!(pool[11], b"IBUINibLNEVersionKey");
        // A reference is the key's index and the id little-endian; an
        // inline string is the key's index, a raw 0x08, the length, bytes.
        assert!(
            archive.obj.windows(5).any(|w| w == [0x8a, 1, 0, 0, 0]),
            "a reference stands behind varint(10)"
        );
        let hello = [&varint(5)[..], &[0x08], &varint(5)[..], b"Hello"].concat();
        assert!(
            archive.obj.windows(hello.len()).any(|w| w == hello),
            "an inline string opens with varint(5) and a raw form byte"
        );
    }

    #[test]
    fn the_class_table_opens_with_the_classes_the_encoder_knows() {
        let archive = build(&sample());
        let names: Vec<String> = archive
            .classes
            .iter()
            .map(|c| String::from_utf8(c.clone()).expect("a class name"))
            .collect();
        // The head is fixed: NSDictionary is a record's class and stands
        // at its head place, the records' other classes follow in order.
        assert_eq!(
            names,
            [
                "NSString",
                "UIClassSwapper",
                "NSDictionary",
                "NSObject",
                "UIProxyObject",
                "UIView",
                "UILabel"
            ]
        );
        assert_eq!(archive.a, vec![0, 0, 1, 0, 0, 1, 1]);
    }

    #[test]
    fn records_round_trip_through_the_stream() {
        let archive = build(&sample());
        let records = archive.records().expect("records");
        assert_eq!(records.len(), 3);
        assert_eq!(records[1].class, "UIView");
        assert!(
            matches!(&records[0].properties[0].1, Value::Inline(s) if s == "Launch Screen"),
            "the dict's name is an inline string"
        );
        assert!(matches!(records[0].properties[1].1, Value::Number(100000)));
        assert!(matches!(records[0].properties[2].1, Value::Reference(1)));
        assert!(matches!(&records[2].properties[0].1, Value::Inline(s) if s == "Hello"));
        let mut pool = Pool::new();
        for s in &archive.pool {
            pool.intern(&String::from_utf8_lossy(s));
        }
        let stream = write_records(&records, &mut pool);
        assert_eq!(stream, archive.obj, "the stream rebuilds from its records");
        assert_eq!(
            read_records(&stream, stream.len(), pool.strings()).expect("re-read"),
            records
        );
    }

    /// Archives compiled by Apple's own toolchain - a shipping app's
    /// payloads, say - named by `XTOOL_GT_NIBS` as a directory to walk.
    /// A corpus of xtool's own older output is not ground truth: read it
    /// as a fixture, not as Apple's bytes.
    fn ground_truth_nibs() -> Vec<std::path::PathBuf> {
        let Ok(root) = std::env::var("XTOOL_GT_NIBS") else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let mut stack = vec![std::path::PathBuf::from(root)];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().is_some_and(|e| e == "nib") {
                    out.push(path);
                }
            }
        }
        out.sort();
        out
    }

    #[test]
    fn an_apple_ios_stream_rebuilds_byte_for_byte_from_its_records() {
        let paths = ground_truth_nibs();
        if paths.len() < 20 {
            return; // no ground truth on this host
        }
        for path in &paths {
            let data = std::fs::read(path).expect("payload");
            let archive = Archive::read(&data).expect("Apple's payload reads");
            assert_eq!(
                archive.write(),
                data,
                "the archive rebuilds byte for byte: {}",
                path.display()
            );
            assert_eq!(
                archive.a.len(),
                archive.classes.len(),
                "one varint per class: {}",
                path.display()
            );
            assert_eq!(
                archive.a.iter().sum::<u64>() as u32,
                archive.objects,
                "the tallies name every object: {}",
                path.display()
            );
            let records = archive
                .records()
                .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            assert_eq!(
                records.len() as u32,
                archive.objects,
                "one record per object: {}",
                path.display()
            );
            let mut pool = Pool::new();
            for s in &archive.pool {
                pool.intern(&String::from_utf8_lossy(s));
            }
            assert_eq!(
                write_records(&records, &mut pool),
                archive.obj,
                "the stream rebuilds from its records: {}",
                path.display()
            );
        }
    }

    #[test]
    fn an_appkit_stream_is_not_the_ios_record_grammar() {
        let Some(bytes) = apple_archive() else {
            return; // no SDK on this host
        };
        let archive = Archive::read(&bytes).expect("Apple's archive reads");
        assert!(!archive.tokens().expect("tokens parse").is_empty());
        let error = archive
            .records()
            .expect_err("AppKit's stream is not the iOS record grammar");
        assert!(error.to_string().contains("pool index"), "{error}");
    }
}
