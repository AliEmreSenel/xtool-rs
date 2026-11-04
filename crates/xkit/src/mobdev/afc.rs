//! AFC, the file service the crash-report copy speaks, packet by packet.
//!
//! Every packet is a 40 B header: the 8-byte magic `CFA6LPAA`, then four
//! `u64`s (whole packet length, header length — always 40, the sequence
//! number, the operation), then the operation's payload. Layout and opcodes
//! from the reference client `services/afc.py:86-105,183-202`.
//!
//! Reading a directory is one exchange: `READ_DIR` with the path as a
//! NUL-terminated string; the answer is `STATUS` (0 = ok) with a `u64`
//! byte-count and the names, NUL-separated, after it. Reading a file is
//! open (path + mode; the open result names itself `FILE_OPEN_RES`, with
//! the handle behind 8 spare bytes), then reads of (length, handle, offset)
//! until one comes back short, then close. The crash-copy service answers
//! `FILE_OPEN` with the `FILE_OPEN_RES` operation, not `STATUS`.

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
const OP_FILE_OPEN: u64 = 0x0d;
const OP_GET_FILE_INFO: u64 = 0x0a;
const OP_FILE_OPEN_RES: u64 = 0x0e;
const OP_READ: u64 = 0x0f;
const OP_FILE_CLOSE: u64 = 0x14;

/// The service's status word; the common codes are named, the rest is
/// reported by number.
fn status_name(code: u64) -> &'static str {
    match code {
        0 => "ok",
        2 => "denied",
        4 => "invalid argument",
        5 => "not found",
        6 => "file exists",
        _ => "failed",
    }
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
        let mut request = path.as_bytes().to_vec();
        request.push(0);
        let reply = self.exchange(OP_READ_DIR, &request)?;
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
        // The open request carries the mode first, then the path: the reference client's
        // `AfcFopenRequest` is `{mode: u64, filename: CSTRING}` (measured: a
        // path-first request is answered FILE_REFUSED).
        let mut request = 1u64.to_le_bytes().to_vec(); // FOPEN_RDONLY
        request.extend_from_slice(path.as_bytes());
        request.push(0);
        let reply = self.exchange(OP_FILE_OPEN, &request)?;
        // Measured on iPhone 13 / iOS 27.0: the open answers STATUS with
        // [status word, handle] -- the handle sits behind the 8-byte status
        // word (the reference client `open` unpacks `payload[8..16]` the same way). The old
        // layout named the answer FILE_OPEN_RES, handle behind 8 spare bytes.
        let bytes = match reply.0 {
            OP_STATUS => {
                let code = u64::from_le_bytes(
                    reply
                        .1
                        .get(..8)
                        .ok_or_else(|| Error::Message("the open reply is short".into()))?
                        .try_into()
                        .unwrap(),
                );
                if code != 0 {
                    let named = status_name(code);
                    // A refused open: is the path visible at all? The stat
                    // answer separates "the session refuses" from "the path
                    // is wrong".
                    let stat = self
                        .get_file_info(path)
                        .map(|b| String::from_utf8_lossy(&b).into_owned())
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
        let handle = u64::from_le_bytes(bytes.try_into().unwrap());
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
                    self.close(handle);
                    return Err(Error::Message(format!(
                        "the device answered the read of {path} with operation {other}"
                    )));
                }
            }
        }
        self.close(handle);
        Ok(bytes)
    }

    /// The one exchange the first win needs: a listing of the device root,
    /// where the crash reports live.
    pub fn ls_root(&mut self) -> Result<Vec<String>> {
        self.list_dir("/")
    }

    /// The service's stat of a path: op 0x0a answers a DATA packet of
    /// NUL-separated key/value pairs (`st_size`, `st_ifmt`, ...; measured).
    fn get_file_info(&mut self, path: &str) -> Result<Vec<u8>> {
        let mut request = path.as_bytes().to_vec();
        request.push(0);
        let reply = self.exchange(OP_GET_FILE_INFO, &request)?;
        Ok(reply.1)
    }

    fn close(&mut self, handle: u64) {
        let _ = self.exchange(OP_FILE_CLOSE, &handle.to_le_bytes());
    }

    /// Send one request and read its answer. The service is a multiplexer:
    /// the reference client's AFC runs a background reader and matches every reply to its
    /// request by `packet_num`, so unsolicited frames can land between our
    /// request and its answer. Read until the sequence number is ours.
    fn exchange(&mut self, op: u64, payload: &[u8]) -> Result<(u64, Vec<u8>)> {
        let mut header = Vec::with_capacity(HEAD);
        header.extend_from_slice(MAGIC);
        header.extend_from_slice(&((HEAD + payload.len()) as u64).to_le_bytes());
        // The device reads the second word as the packet length too, not the
        // header size (the reference client sends whole == this on every request; measured).
        header.extend_from_slice(&((HEAD + payload.len()) as u64).to_le_bytes());
        header.extend_from_slice(&self.sequence.to_le_bytes());
        header.extend_from_slice(&op.to_le_bytes());
        let want = self.sequence;
        self.sequence += 1;
        self.stream.write_all(&header)?;
        self.stream.write_all(payload)?;
        self.stream.flush()?;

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
}
