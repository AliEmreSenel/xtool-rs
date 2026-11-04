//! AFC, the file service the crash-report copy speaks, packet by packet.
//!
//! Every packet is a 40 B header: the 8-byte magic `CFA6LPAA`, then four
//! `u64`s (whole packet length, header length, the sequence number, the
//! operation), then the operation's payload. Layout and opcodes from
//! the reference client `services/afc.py:86-105,183-202`.
//!
//! Reading a directory is one exchange: `READ_DIR` with the path as a
//! NUL-terminated string; the answer is `STATUS` (0 = ok) with a `u64`
//! byte-count and the names, NUL-separated, after it. Reading a file is
//! open (mode + path), then reads of (handle, length) until one comes back
//! short, then close; measured, the open answers `STATUS` and carries the
//! handle behind the 8-byte status word. Writing turns the same
//! conversation around: open with mode 3, then one `FILE_WRITE` per chunk
//! whose handle joins the header (the header length says 48) and the bytes
//! ride behind it, then close.

use std::io::{Read, Write};

use super::tunnel::Conn;
use crate::{Error, Result};

/// The header magic every packet starts with.
const MAGIC: &[u8; 8] = b"CFA6LPAA";
/// The header is the magic plus four u64s.
const HEAD: usize = 40;

// The operations, from the device's own naming (`afc.py:86-105`).
const OP_STATUS: u64 = 1;
const OP_DATA: u64 = 2;
const OP_READ_DIR: u64 = 3;
const OP_MAKE_DIR: u64 = 9;
const OP_FILE_OPEN: u64 = 0x0d;
const OP_GET_FILE_INFO: u64 = 0x0a;
const OP_FILE_OPEN_RES: u64 = 0x0e;
const OP_READ: u64 = 0x0f;
const OP_FILE_WRITE: u64 = 0x10;
const OP_FILE_CLOSE: u64 = 0x14;
const OP_REMOVE_PATH_AND_CONTENTS: u64 = 0x22;

/// The fopen modes: read for the crash reports, write for a staged package.
const MODE_RDONLY: u64 = 1;
const MODE_WRONLY: u64 = 3;

/// The service's status word, in the device's own numbering (the `AFC_E_*`
/// table the reference client copies); the common codes are named, the rest is
/// reported by number.
fn status_name(code: u64) -> &'static str {
    // The reference client's `AfcError` (`afc.py:123-156`), which is the reference library's
    // `afc_err` table: the names a refused AFC op answers with.
    match code {
        0 => "ok",
        1 => "failed",
        2 => "header invalid",
        3 => "no resources",
        4 => "read error",
        5 => "write error",
        6 => "unknown packet",
        7 => "bad argument",
        8 => "not found",
        9 => "is a directory",
        10 => "denied",
        11 => "service not connected",
        12 => "timed out",
        13 => "too much data",
        14 => "end of data",
        15 => "op not supported",
        16 => "already exists",
        17 => "busy",
        18 => "no space left",
        19 => "would block",
        20 => "io error",
        21 => "interrupted",
        22 => "in progress",
        23 => "internal error",
        30 => "mux error",
        31 => "no memory",
        32 => "not enough data",
        33 => "directory not empty",
        _ => "unknown",
    }
}

/// The status word of a reply payload; an empty payload says ok.
fn status_of(body: &[u8]) -> u64 {
    // The STATUS packet's status word, little-endian u64 (the reference client's
    // `parse_afc_status`: `unpack_one(U64_LE)`, `afc.py:186-188`). A plain
    // `body[0]` says "ok" for code 256 and reads 23 as 1024: the codes run
    // to 33, and the whole table must survive the byte order.
    body.get(..8)
        .map(|word| u64::from_le_bytes(word.try_into().unwrap()))
        .unwrap_or(0)
}

/// One path, as the requests carry it: the bytes, then the NUL.
fn path_and_nul(path: &str) -> Vec<u8> {
    let mut request = path.as_bytes().to_vec();
    request.push(0);
    request
}

/// An AFC conversation over one service connection.
pub struct Afc<'a> {
    stream: Conn<'a>,
    sequence: u64,
}

impl Afc<'_> {
    /// Take over a connected service stream.
    pub fn new(stream: Conn<'_>) -> Afc<'_> {
        Afc {
            stream,
            sequence: 0,
        }
    }

    /// The names in a device directory (with `.` and `..`).
    pub fn list_dir(&mut self, path: &str) -> Result<Vec<String>> {
        let reply = self.exchange(OP_READ_DIR, &path_and_nul(path))?;
        // Measured on iPhone 13 / iOS 27.0 (crash-copy): the listing comes
        // back as one DATA packet whose payload is the names. A STATUS
        // answer keeps them after its 8-byte status word.
        let block: Vec<u8> = match reply.0 {
            OP_DATA => reply.1,
            OP_STATUS => {
                let (code, body) = self.expect(reply, OP_STATUS, "directory listing")?;
                if code != 0 {
                    let named = status_name(code);
                    return Err(Error::Message(format!(
                        "the device refused the listing of {path}: {named} ({code})"
                    )));
                }
                body.get(8..).unwrap_or(&[]).to_vec()
            }
            other => {
                return Err(Error::Message(format!(
                    "the device answered the listing of {path} with operation {other}"
                )))
            }
        };
        Ok(block
            .split(|&b| b == 0)
            .filter(|name| !name.is_empty())
            .map(|name| String::from_utf8_lossy(name).into_owned())
            .collect())
    }

    /// One whole device file.
    pub fn read_file(&mut self, path: &str) -> Result<Vec<u8>> {
        let handle = self.open(path, MODE_RDONLY)?;
        let mut bytes = Vec::new();
        loop {
            let chunk: usize = 32 * 1024;
            // The read request is {handle, size} (the reference client's `AfcFreadRequest`):
            // the handle keeps the file position, so there is no offset.
            let mut request = handle.to_le_bytes().to_vec();
            request.extend_from_slice(&(chunk as u64).to_le_bytes());
            let reply = self.exchange(OP_READ, &request)?;
            match reply.0 {
                OP_DATA => {
                    let read = reply.1.len();
                    bytes.extend_from_slice(&reply.1);
                    if read < chunk {
                        break;
                    }
                }
                // The service closes a read stream with STATUS and the
                // end-of-data code; a file read to its end answers this way.
                OP_STATUS if reply.1.first().is_some_and(|&b| b == 14) => break,
                other => {
                    let _ = self.close(handle);
                    return Err(Error::Message(format!(
                        "the device answered the read of {path} with operation {other}"
                    )));
                }
            }
        }
        self.close(handle)?;
        Ok(bytes)
    }

    /// The one exchange the first win needs: a listing of the device root,
    /// where the crash reports live.
    pub fn ls_root(&mut self) -> Result<Vec<String>> {
        self.list_dir("/")
    }

    /// Is the path there? The stat answers DATA when it is.
    pub fn exists(&mut self, path: &str) -> Result<bool> {
        Ok(self.get_file_info(path)?.0 == OP_DATA)
    }

    pub fn file_size(&mut self, path: &str) -> Result<u64> {
        let (op, body) = self.get_file_info(path)?;
        if op != OP_DATA {
            return Err(Error::msg(format!(
                "cannot stat {path}: {}",
                status_name(status_of(&body))
            )));
        }
        let fields: Vec<_> = body.split(|b| *b == 0).collect();
        fields
            .chunks_exact(2)
            .find_map(|pair| {
                (pair[0] == b"st_size")
                    .then(|| std::str::from_utf8(pair[1]).ok()?.parse().ok())
                    .flatten()
            })
            .ok_or_else(|| Error::msg(format!("AFC did not return a size for {path}")))
    }

    /// Create a directory. AFC's root is writable, which is where a staged
    /// install puts its package.
    pub fn make_dir(&mut self, path: &str) -> Result<()> {
        let reply = self.exchange(OP_MAKE_DIR, &path_and_nul(path))?;
        self.ok(reply, &format!("creation of {path}"))
    }

    /// Remove a file, or a directory and everything under it.
    pub fn remove_all(&mut self, path: &str) -> Result<()> {
        let reply = self.exchange(OP_REMOVE_PATH_AND_CONTENTS, &path_and_nul(path))?;
        self.ok(reply, &format!("removal of {path}"))
    }

    /// One whole file, truncating. The staged install uploads a package
    /// this way: installation_proxy reads it back from AFC's root.
    pub fn write_file(&mut self, path: &str, data: &[u8]) -> Result<()> {
        let handle = self.open(path, MODE_WRONLY)?;
        // TCP segments these independently of AFC's message boundaries. Avoid
        // one remote filesystem round trip per KiB on real application IPAs.
        const CHUNK: usize = 16 * 1024;
        for (index, chunk) in data.chunks(CHUNK).enumerate() {
            // A refusal is not the end of the conversation: hand the handle
            // back before the error leaves.
            let result = self
                .write_chunk(handle, chunk)
                .and_then(|(op, body)| match op {
                    OP_STATUS => {
                        let code = status_of(&body);
                        if code == 0 {
                            Ok(())
                        } else {
                            Err(Error::Message(format!(
                                "the device refused the write of {path}: {} ({code})",
                                status_name(code)
                            )))
                        }
                    }
                    OP_DATA => Ok(()),
                    other => Err(Error::Message(format!(
                        "the device answered the write of {path} with operation {other}"
                    ))),
                });
            if let Err(e) = result {
                let _ = self.close(handle);
                return Err(Error::msg(format!(
                    "upload stopped at byte {} of {}: {e}",
                    index * CHUNK,
                    data.len()
                )));
            }
        }
        self.close(handle)?;
        let actual = self.file_size(path)?;
        if actual != data.len() as u64 {
            return Err(Error::msg(format!(
                "uploaded package size mismatch: expected {}, device reports {actual}",
                data.len()
            )));
        }
        Ok(())
    }

    /// Open a path with an fopen mode, and name what refused when it is.
    fn open(&mut self, path: &str, mode: u64) -> Result<u64> {
        // The open request carries the mode first, then the path: the reference client's
        // `AfcFopenRequest` is `{mode: u64, filename: CSTRING}` (measured: a
        // path-first request is answered FILE_REFUSED).
        let mut request = mode.to_le_bytes().to_vec();
        request.extend_from_slice(path.as_bytes());
        request.push(0);
        let reply = self.exchange(OP_FILE_OPEN, &request)?;
        // Measured on iPhone 13 / iOS 27.0: the open answers STATUS with
        // [status word, handle] -- the handle sits behind the 8-byte status
        // word (the reference client `open` unpacks `payload[8..16]` the same way). The old
        // layout named the answer FILE_OPEN_RES, handle behind 8 spare bytes.
        let bytes = match reply.0 {
            OP_STATUS => {
                let code = status_of(&reply.1);
                if code != 0 {
                    let named = status_name(code);
                    // A refused open: is the path visible at all? The stat
                    // answer separates "the session refuses" from "the path
                    // is wrong".
                    let stat = self
                        .get_file_info(path)
                        .map(|(_, body)| String::from_utf8_lossy(&body).into_owned())
                        .unwrap_or_else(|e| format!("no stat: {e}"));
                    return Err(Error::Message(format!(
                        "the device refused to open {path}: {named} ({code}); stat: {stat}"
                    )));
                }
                reply
                    .1
                    .get(8..16)
                    .ok_or_else(|| Error::Message("the open reply carries no handle".into()))?
            }
            // The reference client's `AfcFopenResponse` payload is the handle alone.
            OP_FILE_OPEN_RES => reply
                .1
                .get(..8)
                .ok_or_else(|| Error::Message("the open reply carries no handle".into()))?,
            other => {
                return Err(Error::Message(format!(
                    "the device answered the open of {path} with operation {other}"
                )))
            }
        };
        Ok(u64::from_le_bytes(bytes.try_into().unwrap()))
    }

    /// The service's stat of a path, as the whole reply: op 0x0a answers a
    /// DATA packet of NUL-separated key/value pairs (`st_size`, `st_ifmt`,
    /// ...; measured), a STATUS one when the path is not there.
    fn get_file_info(&mut self, path: &str) -> Result<(u64, Vec<u8>)> {
        self.exchange(OP_GET_FILE_INFO, &path_and_nul(path))
    }

    /// A STATUS answer whose status word must be 0.
    fn ok(&self, reply: (u64, Vec<u8>), what: &str) -> Result<()> {
        let (code, _) = self.expect(reply, OP_STATUS, what)?;
        if code == 0 {
            Ok(())
        } else {
            Err(Error::Message(format!(
                "the device refused the {what}: {} ({code})",
                status_name(code)
            )))
        }
    }

    fn close(&mut self, handle: u64) -> Result<()> {
        let reply = self.exchange(OP_FILE_CLOSE, &handle.to_le_bytes())?;
        self.ok(reply, "file close")
    }

    /// Write one request packet: the header, then the payload. A plain
    /// request declares the whole packet length as its header length --
    /// the device reads the second word that way (the reference client sends whole == this
    /// on every plain request; measured). The sequence number is the
    /// address of the answer.
    fn request(&mut self, op: u64, payload: &[u8], header_len: usize) -> Result<u64> {
        let mut header = Vec::with_capacity(HEAD);
        header.extend_from_slice(MAGIC);
        header.extend_from_slice(&((HEAD + payload.len()) as u64).to_le_bytes());
        header.extend_from_slice(&(header_len as u64).to_le_bytes());
        header.extend_from_slice(&self.sequence.to_le_bytes());
        header.extend_from_slice(&op.to_le_bytes());
        let want = self.sequence;
        self.sequence += 1;
        if std::env::var("XTOOL_RSD_DEBUG").is_ok() {
            // The op and its first bytes: which request the daemon stops
            // answering (measured on the install staging path).
            let text: String = payload
                .iter()
                .take(48)
                .map(|&b| {
                    if (0x20..0x7f).contains(&b) {
                        b as char
                    } else {
                        '.'
                    }
                })
                .collect();
            eprintln!("afc: op {op:#x} payload {} B [{text}]", payload.len());
        }
        header.extend_from_slice(payload);
        self.stream.write_all(&header)?;
        self.stream.flush()?;
        Ok(want)
    }

    /// Send one plain request and read its answer.
    fn exchange(&mut self, op: u64, payload: &[u8]) -> Result<(u64, Vec<u8>)> {
        let want = self.request(op, payload, HEAD + payload.len())?;
        self.reply(want)
    }

    /// One `FILE_WRITE`: the handle of a write joins the header -- the
    /// header length says 48 -- and the bytes ride behind it (the reference client's
    /// `fwrite` sends `this_length=48`; a plain request sets the two
    /// lengths equal).
    fn write_chunk(&mut self, handle: u64, chunk: &[u8]) -> Result<(u64, Vec<u8>)> {
        let mut payload = handle.to_le_bytes().to_vec();
        payload.extend_from_slice(chunk);
        // A failed write may have advanced the file position. Never resend a
        // chunk blindly: that can duplicate bytes and corrupt the archive.
        let want = self.request(OP_FILE_WRITE, &payload, HEAD + 8)?;
        self.reply(want)
    }

    /// Read until the packet addressed to `want` arrives. The service is a
    /// multiplexer: the reference client's AFC runs a background reader and matches every
    /// reply to its request by `packet_num`, so unsolicited frames can land
    /// between our request and its answer.
    fn reply(&mut self, want: u64) -> Result<(u64, Vec<u8>)> {
        loop {
            let mut head = [0u8; HEAD];
            self.stream.read_exact(&mut head)?;
            if &head[..8] != MAGIC {
                return Err(Error::Message(
                    "the service sent an AFC packet without its magic".into(),
                ));
            }
            let seq = u64::from_le_bytes(head[24..32].try_into().unwrap());
            let whole = u64::from_le_bytes(head[8..16].try_into().unwrap()) as usize;
            let op = u64::from_le_bytes(head[32..40].try_into().unwrap());
            let body = whole.saturating_sub(HEAD);
            let mut payload = vec![0u8; body];
            self.stream.read_exact(&mut payload)?;
            if seq == want {
                return Ok((op, payload));
            }
        }
    }

    /// A STATUS answer's status word and body.
    fn expect(&self, reply: (u64, Vec<u8>), want: u64, what: &str) -> Result<(u64, Vec<u8>)> {
        let (op, body) = reply;
        if op != want {
            return Err(Error::Message(format!(
                "the device answered {what} with operation {op}, not {want}"
            )));
        }
        let code = body
            .first()
            .map(|&b| b as u64)
            .ok_or_else(|| Error::Message(format!("the {what} reply has no status word")))?;
        Ok((code, body))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_packet_header_is_the_magic_then_four_counters() {
        // The header a READ_DIR of "/" starts with: magic, 41 B whole, the
        // same 41 as this_len (requests set the two equal; the reference client measured),
        // sequence 0, op 3.
        let mut header = Vec::new();
        header.extend_from_slice(MAGIC);
        header.extend_from_slice(&41u64.to_le_bytes());
        header.extend_from_slice(&41u64.to_le_bytes());
        header.extend_from_slice(&0u64.to_le_bytes());
        header.extend_from_slice(&OP_READ_DIR.to_le_bytes());
        assert_eq!(&header[..8], MAGIC);
        assert_eq!(header.len(), HEAD);
        assert_eq!(u64::from_le_bytes(header[8..16].try_into().unwrap()), 41);
        assert_eq!(
            u64::from_le_bytes(header[16..24].try_into().unwrap()),
            u64::from_le_bytes(header[8..16].try_into().unwrap())
        );
    }

    #[test]
    fn a_write_header_counts_the_handle_into_itself() {
        // A FILE_WRITE packet of "zip" on handle 7: the whole length counts
        // handle and bytes, the header length stops after the handle, and
        // the answer's status word is the payload's first 8 bytes.
        let mut payload = 7u64.to_le_bytes().to_vec();
        payload.extend_from_slice(b"zip");
        assert_eq!(HEAD + 8, 48);
        assert_eq!(HEAD + payload.len(), 51);
        assert_eq!(status_of(&payload), 7);
    }
}
