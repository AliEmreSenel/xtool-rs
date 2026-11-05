//! RemoteXPC's object encoding, from the wire the device speaks.
//!
//! A message is a wrapper header (magic `0x29B00B92`, flags, the payload's
//! byte size, a message id), then a payload header (magic `0x42133742`,
//! protocol 5) and one XPC object. An object is a `u32` type and a body; the
//! layout is verified from `the reference client/remote/xpc_message.py:150-235`.
//!
//! The rule that bites: padding is **relative to each value's start**, not to
//! the enclosing container. Dictionary keys are NUL-terminated C strings
//! padded to a multiple of 4 (no length prefix); strings and data are
//! u32-prefixed and padded the same way. A container whose declared length is
//! not a multiple of 4 leaves the objects after it unaligned, so every
//! decoder here tracks offsets and pads from the field's own start.

use crate::{Error, Result};

/// The wrapper header's magic; every message starts with it.
pub const WRAPPER_MAGIC: u32 = 0x29B0_0B92;
/// The payload header's magic.
pub const PAYLOAD_MAGIC: u32 = 0x4213_3742;
/// The protocol version this codec writes.
pub const PROTOCOL_VERSION: u32 = 5;

/// Set on every wrapper.
pub const FLAG_ALWAYS_SET: u32 = 0x1;
/// The wrapper carries a payload.
pub const FLAG_DATA_PRESENT: u32 = 0x100;
/// The sender expects an answer on the reply channel.
pub const FLAG_WANTING_REPLY: u32 = 0x10000;
/// Opens a file's transfer stream on the receiving side: the file's bytes
/// follow on that stream as plain DATA frames.
pub const FLAG_FILE_TX_STREAM_RESPONSE: u32 = 0x200_0000;

/// One XPC value. Only the types RemoteXPC puts on the wire appear here.
#[derive(Debug, Clone, PartialEq)]
pub enum Xpc {
    Null,
    Bool(bool),
    Int64(i64),
    UInt64(u64),
    Double(f64),
    Date(i64),
    Data(Vec<u8>),
    String(String),
    Uuid([u8; 16]),
    Fd(u32),
    /// The daemon's file-transfer announcement: a transfer id and the
    /// dictionary describing the transfer — its size is the `s` key. The
    /// bytes themselves travel on a stream of their own.
    FileTransfer {
        id: u64,
        object: Box<Xpc>,
    },
    Array(Vec<Xpc>),
    /// Ordered: the wire keeps the device's key order.
    Dict(Vec<(String, Xpc)>),
}

const T_NULL: u32 = 0x1000;
const T_BOOL: u32 = 0x2000;
const T_INT64: u32 = 0x3000;
const T_UINT64: u32 = 0x4000;
const T_DOUBLE: u32 = 0x5000;
const T_DATE: u32 = 0x7000;
const T_DATA: u32 = 0x8000;
const T_STRING: u32 = 0x9000;
const T_UUID: u32 = 0xa000;
const T_FD: u32 = 0xb000;
const T_FILE_TRANSFER: u32 = 0x1a000;
const T_ARRAY: u32 = 0xe000;
const T_DICT: u32 = 0xf000;

impl Xpc {
    /// The wire bytes of this object: type tag and body, padded as the device pads.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.write(&mut out);
        out
    }

    /// Parse one object from the front of `bytes`; the rest is returned.
    pub fn decode(bytes: &[u8]) -> Result<(Xpc, Vec<u8>)> {
        let end = bytes.len();
        let (value, at) = Self::read(bytes, 0, end)?;
        Ok((value, bytes[at..].to_vec()))
    }

    /// The text of a string value.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Xpc::String(text) => Some(text),
            _ => None,
        }
    }

    fn write(&self, out: &mut Vec<u8>) {
        match self {
            Xpc::Null => out.extend_from_slice(&T_NULL.to_le_bytes()),
            Xpc::Bool(yes) => {
                out.extend_from_slice(&T_BOOL.to_le_bytes());
                out.extend_from_slice(&u32::from(*yes).to_le_bytes());
            }
            Xpc::Int64(v) => {
                out.extend_from_slice(&T_INT64.to_le_bytes());
                out.extend_from_slice(&v.to_le_bytes());
            }
            Xpc::UInt64(v) => {
                out.extend_from_slice(&T_UINT64.to_le_bytes());
                out.extend_from_slice(&v.to_le_bytes());
            }
            Xpc::Double(v) => {
                out.extend_from_slice(&T_DOUBLE.to_le_bytes());
                out.extend_from_slice(&v.to_bits().to_le_bytes());
            }
            Xpc::Date(v) => {
                out.extend_from_slice(&T_DATE.to_le_bytes());
                out.extend_from_slice(&v.to_le_bytes());
            }
            Xpc::Data(bytes) => {
                out.extend_from_slice(&T_DATA.to_le_bytes());
                write_padded(out, bytes);
            }
            Xpc::String(text) => {
                out.extend_from_slice(&T_STRING.to_le_bytes());
                let mut cstring = text.as_bytes().to_vec();
                cstring.push(0);
                write_padded(out, &cstring);
            }
            Xpc::Uuid(bytes) => {
                out.extend_from_slice(&T_UUID.to_le_bytes());
                out.extend_from_slice(bytes);
            }
            Xpc::Fd(fd) => {
                out.extend_from_slice(&T_FD.to_le_bytes());
                out.extend_from_slice(&fd.to_le_bytes());
            }
            Xpc::FileTransfer { id, object } => {
                // A fixed layout, not a size-prefixed one: the id, then the
                // object (`xpc_message.py:153-157`).
                out.extend_from_slice(&T_FILE_TRANSFER.to_le_bytes());
                out.extend_from_slice(&id.to_le_bytes());
                object.write(out);
            }
            Xpc::Array(items) => {
                out.extend_from_slice(&T_ARRAY.to_le_bytes());
                let mut body = Vec::new();
                // The container declares its item count up front; the items
                // follow, self-delimiting by type, with no per-item length.
                body.extend_from_slice(&(items.len() as u32).to_le_bytes());
                for item in items {
                    item.write(&mut body);
                }
                out.extend_from_slice(&(body.len() as u32).to_le_bytes());
                out.extend_from_slice(&body);
            }
            Xpc::Dict(entries) => {
                out.extend_from_slice(&T_DICT.to_le_bytes());
                let mut body = Vec::new();
                // As in an array: the count comes first, then key/value pairs
                // back to back — a padded C-string key, then the value.
                body.extend_from_slice(&(entries.len() as u32).to_le_bytes());
                for (key, value) in entries {
                    write_key(&mut body, key);
                    value.write(&mut body);
                }
                out.extend_from_slice(&(body.len() as u32).to_le_bytes());
                out.extend_from_slice(&body);
            }
        }
    }

    /// Read one object from `bytes[at..end]`; returns the offset after it.
    fn read(bytes: &[u8], at: usize, end: usize) -> Result<(Xpc, usize)> {
        let type_id = take_u32(bytes, at, end)?;
        let at = at + 4;
        match type_id {
            T_NULL => Ok((Xpc::Null, at)),
            T_BOOL => Ok((Xpc::Bool(take_u32(bytes, at, end)? != 0), at + 4)),
            T_INT64 => Ok((Xpc::Int64(take_u64(bytes, at, end)? as i64), at + 8)),
            T_UINT64 => Ok((Xpc::UInt64(take_u64(bytes, at, end)?), at + 8)),
            T_DOUBLE => Ok((
                Xpc::Double(f64::from_bits(take_u64(bytes, at, end)?)),
                at + 8,
            )),
            T_DATE => Ok((Xpc::Date(take_u64(bytes, at, end)? as i64), at + 8)),
            T_DATA => {
                let (raw, next) = take_padded(bytes, at, end)?;
                Ok((Xpc::Data(raw.to_vec()), next))
            }
            T_STRING => {
                let (raw, next) = take_padded(bytes, at, end)?;
                let body = raw.split_last().map(|(_, head)| head).unwrap_or(raw);
                Ok((Xpc::String(utf8(body, "string")?), next))
            }
            T_UUID => {
                need(at + 16, end, "uuid")?;
                let mut uuid = [0u8; 16];
                uuid.copy_from_slice(&bytes[at..at + 16]);
                Ok((Xpc::Uuid(uuid), at + 16))
            }
            T_FD => Ok((Xpc::Fd(take_u32(bytes, at, end)?), at + 4)),
            T_FILE_TRANSFER => {
                let id = take_u64(bytes, at, end)?;
                let (object, next) = Self::read(bytes, at + 8, end)?;
                Ok((
                    Xpc::FileTransfer {
                        id,
                        object: Box::new(object),
                    },
                    next,
                ))
            }
            T_ARRAY => {
                let (body_end, next) = take_span(bytes, at, end, "array")?;
                let count = take_u32(bytes, at + 4, body_end)? as usize;
                let mut cursor = at + 8;
                let mut items = Vec::new();
                for _ in 0..count {
                    let (item, after) = Self::read(bytes, cursor, body_end)?;
                    items.push(item);
                    cursor = after;
                }
                if cursor != body_end {
                    return Err(trailing("array"));
                }
                Ok((Xpc::Array(items), next))
            }
            T_DICT => {
                let (body_end, next) = take_span(bytes, at, end, "dictionary")?;
                let count = take_u32(bytes, at + 4, body_end)? as usize;
                let mut cursor = at + 8;
                let mut entries = Vec::new();
                for _ in 0..count {
                    let (key, value_at) = take_key(bytes, cursor, body_end)?;
                    let (value, after) = Self::read(bytes, value_at, body_end)?;
                    entries.push((utf8(key, "key")?, value));
                    cursor = after;
                }
                if cursor != body_end {
                    return Err(trailing("dictionary"));
                }
                Ok((Xpc::Dict(entries), next))
            }
            other => Err(Error::Message(format!("unsupported xpc type {other:#x}"))),
        }
    }
}

/// A u32-prefixed, 4-padded byte run. Padding is relative to the value's
/// body (the bytes after the type tag), so it is a function of the length
/// alone: `(4 - (4 + len) % 4) % 4`.
fn write_padded(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(bytes);
    for _ in 0..pad_after(bytes.len()) {
        out.push(0);
    }
}

fn pad_after(len: usize) -> usize {
    (4 - (4 + len) % 4) % 4
}

/// Dictionary keys: a NUL-terminated C string padded to 4, no length prefix.
fn write_key(out: &mut Vec<u8>, key: &str) {
    out.extend_from_slice(key.as_bytes());
    out.push(0);
    while out.len() % 4 != 0 {
        out.push(0);
    }
}

fn take_padded(bytes: &[u8], at: usize, end: usize) -> Result<(&[u8], usize)> {
    let len = take_u32(bytes, at, end)? as usize;
    need(at + 4 + len, end, "prefixed bytes")?;
    // The padding belongs to the value: the next value starts one step
    // further, so the offset has to skip it.
    Ok((&bytes[at + 4..at + 4 + len], at + 4 + len + pad_after(len)))
}

/// A key at `at`: bytes up to its NUL, then padding to a multiple of 4
/// measured from `at` (the entry's start), not from the buffer's start.
fn take_key(bytes: &[u8], at: usize, end: usize) -> Result<(&[u8], usize)> {
    let nul = bytes[at..end]
        .iter()
        .position(|&b| b == 0)
        .ok_or_else(|| Error::Message("truncated xpc: key".into()))?;
    let mut next = at + nul + 1;
    while next % 4 != at % 4 {
        next += 1;
    }
    need(next, end, "key padding")?;
    Ok((&bytes[at..at + nul], next))
}

fn take_u32(bytes: &[u8], at: usize, end: usize) -> Result<u32> {
    need(at + 4, end, "u32")?;
    Ok(u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()))
}

fn take_u64(bytes: &[u8], at: usize, end: usize) -> Result<u64> {
    need(at + 8, end, "u64")?;
    Ok(u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap()))
}

/// The (content end, next object) pair of a u32-prefixed span at `at`.
fn take_span(bytes: &[u8], at: usize, end: usize, what: &str) -> Result<(usize, usize)> {
    let len = take_u32(bytes, at, end)? as usize;
    need(at + 4 + len, end, what)?;
    Ok((at + 4 + len, at + 4 + len))
}

fn need(to: usize, end: usize, what: &str) -> Result<()> {
    if to > end {
        return Err(Error::Message(format!("truncated xpc: {what}")));
    }
    Ok(())
}

fn utf8(bytes: &[u8], what: &str) -> Result<String> {
    std::str::from_utf8(bytes)
        .map(str::to_string)
        .map_err(|e| Error::Message(format!("xpc {what} is not utf-8: {e}")))
}

fn trailing(what: &str) -> Error {
    Error::Message(format!("xpc {what} does not fill its length"))
}

/// The dictionary RemoteXPC's handshake wants, per the device's own
/// connection code (`remotexpc.py:329-347`).
pub fn handshake_dict(peer_uuid: [u8; 16]) -> Xpc {
    Xpc::Dict(vec![
        ("MessageType".into(), Xpc::String("Handshake".into())),
        ("MessagingProtocolVersion".into(), Xpc::UInt64(7)),
        ("UUID".into(), Xpc::Uuid(peer_uuid)),
        (
            "Properties".into(),
            Xpc::Dict(vec![
                (
                    "RemoteXPCVersionFlags".into(),
                    Xpc::UInt64(0x0100_0000_0000_0006),
                ),
                ("SensitivePropertiesVisible".into(), Xpc::Bool(true)),
            ]),
        ),
        ("Services".into(), Xpc::Dict(vec![])),
    ])
}

/// One wrapper: header fields and the object it carries.
#[derive(Debug, Clone)]
pub struct Wrapper {
    pub flags: u32,
    pub message_id: u64,
    pub payload: Option<Xpc>,
}

impl Wrapper {
    /// A request wrapper: flags follow the device's rule (`create_xpc_wrapper`):
    /// always-set, data present, and wanting-reply when an answer is expected.
    pub fn request(message_id: u64, payload: Xpc, wanting_reply: bool) -> Wrapper {
        let flags = FLAG_ALWAYS_SET
            | FLAG_DATA_PRESENT
            | if wanting_reply { FLAG_WANTING_REPLY } else { 0 };
        Wrapper {
            flags,
            message_id,
            payload: Some(payload),
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let body = match &self.payload {
            Some(payload) => {
                let mut body = PAYLOAD_MAGIC.to_le_bytes().to_vec();
                body.extend_from_slice(&PROTOCOL_VERSION.to_le_bytes());
                body.extend_from_slice(&payload.encode());
                body
            }
            None => Vec::new(),
        };
        let mut out = WRAPPER_MAGIC.to_le_bytes().to_vec();
        out.extend_from_slice(&self.flags.to_le_bytes());
        out.extend_from_slice(&(body.len() as u64).to_le_bytes());
        out.extend_from_slice(&self.message_id.to_le_bytes());
        out.extend_from_slice(&body);
        out
    }

    /// Parse one wrapper from the front of `bytes`; the rest is returned.
    pub fn decode(bytes: &[u8]) -> Result<(Wrapper, Vec<u8>)> {
        let end = bytes.len();
        let magic = take_u32(bytes, 0, end)?;
        if magic != WRAPPER_MAGIC {
            return Err(Error::Message(format!("not an xpc wrapper: {magic:#x}")));
        }
        let flags = take_u32(bytes, 4, end)?;
        let size = take_u64(bytes, 8, end)? as usize;
        let message_id = take_u64(bytes, 16, end)?;
        need(24 + size, end, "wrapper payload")?;
        let body = &bytes[24..24 + size];
        let payload = if body.is_empty() {
            None
        } else {
            let magic = take_u32(body, 0, body.len())?;
            if magic != PAYLOAD_MAGIC {
                return Err(Error::Message(format!("bad xpc payload magic {magic:#x}")));
            }
            let (payload, rest) = Xpc::decode(&body[8..])?;
            if !rest.is_empty() {
                return Err(trailing("payload"));
            }
            Some(payload)
        };
        Ok((
            Wrapper {
                flags,
                message_id,
                payload,
            },
            bytes[24 + size..].to_vec(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(value: Xpc) {
        let bytes = value.encode();
        let (decoded, rest) = Xpc::decode(&bytes).unwrap();
        assert_eq!(decoded, value, "round trip of {value:?}");
        assert!(rest.is_empty(), "the encoding fills the buffer");
    }

    #[test]
    fn a_container_is_a_size_a_count_then_the_objects() {
        // The daemon's own builder (the reference client `xpc_message.py:186-188`)
        // encodes a dictionary as type, u32 size, u32 count, then padded
        // key/value pairs back to back. The init request's empty dictionary is
        // the smallest case, and the daemon rejects anything without the count.
        assert_eq!(
            Xpc::Dict(vec![]).encode(),
            [0, 0xf0, 0, 0, 4, 0, 0, 0, 0, 0, 0, 0]
        );
        assert_eq!(
            Xpc::Array(vec![Xpc::Bool(true)]).encode(),
            [0, 0xe0, 0, 0, 0x0c, 0, 0, 0, 1, 0, 0, 0, 0, 0x20, 0, 0, 1, 0, 0, 0]
        );
    }

    #[test]
    fn a_file_transfer_carries_its_id_and_size_dict() {
        // Measured on iPhone 13 / iOS 27.0: the symbols service announces
        // every file this way, the size under `s`.
        round_trip(Xpc::FileTransfer {
            id: 7,
            object: Box::new(Xpc::Dict(vec![("s".into(), Xpc::UInt64(4096))])),
        });
    }

    #[test]
    fn every_scalar_type_round_trips() {
        for value in [
            Xpc::Null,
            Xpc::Bool(true),
            Xpc::Bool(false),
            Xpc::Int64(i64::MIN),
            Xpc::UInt64(u64::MAX),
            Xpc::Double(1.5),
            Xpc::Date(1_700_000_000_000_000_000),
            Xpc::Fd(7),
            Xpc::Uuid([0xde, 0xad, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x42]),
        ] {
            round_trip(value);
        }
    }

    #[test]
    fn strings_and_data_pad_to_four_from_where_they_start() {
        for len in 0..8 {
            round_trip(Xpc::String("x".repeat(len)));
            round_trip(Xpc::Data(vec![7; len]));
        }
        // "abc" is 4 bytes with its NUL: type, length, three chars, NUL.
        assert_eq!(
            Xpc::String("abc".into()).encode(),
            vec![0x00, 0x90, 0, 0, 4, 0, 0, 0, b'a', b'b', b'c', 0]
        );
    }

    #[test]
    fn a_dictionary_round_trips_in_order() {
        round_trip(Xpc::Dict(vec![
            ("key".into(), Xpc::String("value".into())),
            ("n".into(), Xpc::UInt64(1 << 40)),
            ("deep".into(), Xpc::Array(vec![Xpc::Bool(true), Xpc::Null])),
            ("empty".into(), Xpc::Dict(vec![])),
        ]));
    }

    #[test]
    fn the_handshake_dict_carries_what_the_source_reads() {
        let Xpc::Dict(entries) = handshake_dict([0xab; 16]) else {
            panic!("handshake is a dictionary");
        };
        let keys: Vec<&str> = entries.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            keys,
            [
                "MessageType",
                "MessagingProtocolVersion",
                "UUID",
                "Properties",
                "Services"
            ]
        );
        round_trip(handshake_dict([0xab; 16]));
    }

    #[test]
    fn a_wrapper_frames_its_payload() {
        let wrapper = Wrapper::request(0, handshake_dict([1; 16]), false);
        let bytes = wrapper.encode();
        let (decoded, rest) = Wrapper::decode(&bytes).unwrap();
        assert!(rest.is_empty());
        assert_eq!(decoded.flags, FLAG_ALWAYS_SET | FLAG_DATA_PRESENT);
        assert_eq!(decoded.message_id, 0);
        assert_eq!(decoded.payload, Some(handshake_dict([1; 16])));
    }

    #[test]
    fn an_empty_wrapper_carries_no_payload() {
        let bytes = Wrapper {
            flags: FLAG_ALWAYS_SET,
            message_id: 5,
            payload: None,
        }
        .encode();
        assert_eq!(bytes.len(), 24);
        let (decoded, _) = Wrapper::decode(&bytes).unwrap();
        assert_eq!(decoded.payload, None);
        assert_eq!(decoded.message_id, 5);
    }

    #[test]
    fn truncated_input_is_an_error_not_a_panic() {
        let bytes = Xpc::Dict(vec![("k".into(), Xpc::String("hello".into()))]).encode();
        for cut in 1..bytes.len() {
            let _ = Xpc::decode(&bytes[..cut]);
        }
        assert!(Wrapper::decode(b"nope").is_err());
    }
}
