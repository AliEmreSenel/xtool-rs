//! The RemoteXPC handshake on the RSD port, the manifest behind it, and the
//! endpoint request the RemoteXPC services open on.
//!
//! Frame order, from the reference client's `_do_handshake` (which matches what
//! devicectl emits -- the daemon checks it and drops connections that skip
//! the reply-channel HEADERS): the preface, SETTINGS, WINDOW_UPDATE(0),
//! HEADERS on stream 1, the empty init request, HEADERS on stream 3 (the
//! reply channel), a `0x201` marker frame on stream 1, `INIT_HANDSHAKE` on
//! stream 3, then the SETTINGS ACK. Then the handshake dictionary on stream 1
//! with message id 1 -- the init request took 0, and later ids step by two
//! (`(id + 1) | 1`).
//!
//! The device answers with peer info, then streams the service manifest:
//! XPC dictionaries whose `Services` entry maps a service name to its port
//! (`Port`). Each frame's DATA on stream 1 is one wrapper, and the wrappers
//! concatenate: parse what decodes, keep the rest.
//!
//! Manifest ports are the actual service endpoints. Lockdown shims require
//! RSDCheckin, developer services speak their protocol directly, and services
//! marked UsesRemoteXPC perform the RemoteXPC opening on their advertised port.
//!
//! The same opening on a service's port carries commands: [`XpcSession`]
//! rides requests on the root channel, collects the answer dictionaries, and
//! serves file transfers as plain DATA on streams of their own.

use std::io::{ErrorKind, Read, Write};
use std::time::{Duration, Instant};

use super::h2::{
    self, data_frame, headers_frame, settings_ack_frame, settings_frame, window_update_frame,
    Decoded, Frame, PREFACE,
};
use super::tunnel::{Conn, Net};
use super::xpc::{handshake_dict, Wrapper, Xpc, FLAG_ALWAYS_SET, FLAG_FILE_TX_STREAM_RESPONSE};
use crate::{Error, Result};

/// The label the check-in carries. Measured on iPhone 13 / iOS 27.0: the
/// crash-copy service lists its files under any label, and the reference client
/// opens them with its own; the label is a whitelist, "xtool" is not on it.
const LABEL: &str = "pymobiledevice3";

/// The control stream RSD speaks on.
const ROOT: u32 = 1;
/// The reply channel, opened before the handshake marker.
const REPLY: u32 = 3;
/// The marker frame devicectl puts on the root channel, flags `0x201`.
const MARKER: u32 = 0x201;
/// The first message on the reply channel.
const INIT_HANDSHAKE: u32 = 0x400_001;
/// How long the manifest burst may idle before the read is done.
const MANIFEST_IDLE: Duration = Duration::from_secs(4);

/// One service from the manifest: its name, the port its shim lives on,
/// and whether the service itself sits behind a RemoteXPC endpoint.
#[derive(Debug, Clone)]
pub struct Service {
    pub name: String,
    pub port: u16,
    pub remote_xpc: bool,
}

/// Handshake with the device's RSD and collect the service manifest.
pub fn manifest(net: &mut Net, port: u16, peer_uuid: [u8; 16]) -> Result<Vec<Service>> {
    let mut stream = net.connect(port)?;
    let mut buffer = control_open(&mut stream, peer_uuid)?;
    stream.set_read_timeout(Duration::from_millis(200));

    // The manifest arrives as a burst of dictionaries; the burst ends when
    // the device goes quiet.
    let mut xpc = Vec::new();
    let mut services = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut idle = Instant::now();
    while idle.elapsed() < MANIFEST_IDLE {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                idle = Instant::now();
                buffer.extend_from_slice(&chunk[..n]);
                let (frames, rest) = h2::decode(&buffer);
                buffer = rest;
                for frame in frames {
                    if frame.kind == Frame::Data && frame.stream == ROOT {
                        xpc.extend_from_slice(&frame.body);
                        while let Ok((wrapper, left)) = Wrapper::decode(&xpc) {
                            xpc = left;
                            collect(&wrapper.payload, &mut services);
                        }
                    }
                }
            }
            Err(_) => {}
        }
    }
    services.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(services)
}

/// The handshake on a connected control stream: the opening frames, the
/// SETTINGS answer, and the handshake dictionary at message id 1. The bytes
/// read past the SETTINGS ACK come back with the stream's own reader, so the
/// caller's first read sees them.
fn control_open<S: Read + Write>(stream: &mut S, peer_uuid: [u8; 16]) -> Result<Vec<u8>> {
    let buffer = remote_open(stream)?;
    let handshake = Wrapper::request(1, handshake_dict(peer_uuid), false);
    stream.write_all(&data_frame(ROOT, &handshake.encode()))?;
    stream.flush()?;
    Ok(buffer)
}

fn remote_open<S: Read + Write>(stream: &mut S) -> Result<Vec<u8>> {
    // The window numbers are the daemon's own: the reference client opens with a 16 MiB
    // stream window and a matching connection grant (`remotexpc.py:50-53`). The
    // manifest is 100 KB+ of DATA on one stream and the client never sends a
    // per-stream WINDOW_UPDATE, so a 64 KiB advertised window strands the burst
    // mid-stream: the daemon blocks, times out and cancels.
    let settings: [u8; 12] = [
        0, 3, 0, 0, 0, 100, // MAX_CONCURRENT_STREAMS 100
        0, 4, 1, 0, 0, 0, // INITIAL_WINDOW_SIZE 16777216
    ];
    // The reference client's `create_xpc_wrapper` sets DATA_PRESENT only for a non-empty dict,
    // so the init rides flags 0x1 *with* the empty-dict payload. The daemon
    // rejects the flag on this frame (measured: the manifest burst goes
    // silent when the init carries 0x100).
    let init = Wrapper {
        flags: FLAG_ALWAYS_SET,
        message_id: 0,
        payload: Some(Xpc::Dict(vec![])),
    };
    let marker = Wrapper {
        flags: MARKER,
        message_id: 0,
        payload: None,
    };
    let init_handshake = Wrapper {
        flags: INIT_HANDSHAKE,
        message_id: 0,
        payload: None,
    };
    let opening: Vec<Vec<u8>> = vec![
        PREFACE.to_vec(),
        settings_frame(&settings),
        window_update_frame(0, 16 * 1024 * 1024 - 65535),
        headers_frame(ROOT, &[], false),
        data_frame(ROOT, &init.encode()),
        headers_frame(REPLY, &[], false),
        data_frame(ROOT, &marker.encode()),
        data_frame(REPLY, &init_handshake.encode()),
    ];
    for bytes in opening {
        stream.write_all(&bytes)?;
        stream.flush()?;
    }

    // The device opens with SETTINGS (and window grants); answer the ACK,
    // then send the handshake dictionary at message id 1.
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 8192];
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buffer.extend_from_slice(&chunk[..n]);
                if buffer.len() > 9 && buffer[3] == 0x04 {
                    stream.write_all(&settings_ack_frame())?;
                    stream.flush()?;
                    break;
                }
            }
            Err(_) => {}
        }
    }
    Ok(buffer)
}

/// One request to a manifest-advertised RemoteXPC service. Such services
/// share the HTTP/2 opening but do not send RSD's peer/manifest handshake.
pub fn remote_request<S: Read + Write>(stream: &mut S, request: Xpc) -> Result<Xpc> {
    let mut buffer = remote_open(stream)?;
    stream.write_all(&data_frame(
        ROOT,
        &Wrapper::request(1, request, true).encode(),
    ))?;
    stream.flush()?;
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut payload = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let (frames, rest) = h2::decode(&buffer);
        buffer = rest;
        for frame in frames {
            match frame.kind {
                Frame::Data if frame.stream == ROOT || frame.stream == REPLY => {
                    payload.extend_from_slice(&frame.body);
                    while let Ok((wrapper, rest)) = Wrapper::decode(&payload) {
                        payload = rest;
                        if let Some(Xpc::Dict(entries)) = wrapper.payload {
                            if entries
                                .iter()
                                .any(|(key, _)| key.starts_with("CoreDevice."))
                            {
                                return Ok(Xpc::Dict(entries));
                            }
                        }
                    }
                }
                Frame::Rst | Frame::GoAway => {
                    return Err(Error::msg("RemoteXPC service closed the request"))
                }
                _ => {}
            }
        }
        if Instant::now() >= deadline {
            return Err(Error::msg("RemoteXPC request timed out"));
        }
        match stream.read(&mut chunk) {
            Ok(0) => return Err(Error::msg("RemoteXPC service disconnected")),
            Ok(n) => buffer.extend_from_slice(&chunk[..n]),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) => {}
            Err(e) => return Err(e.into()),
        }
        if buffer.len() + payload.len() > 32 * 1024 * 1024 {
            return Err(Error::msg("RemoteXPC response exceeds 32 MiB"));
        }
    }
}

/// One RemoteXPC session on a manifest service port.
///
/// The opening is RSD's (`remote_open`); requests ride the root channel with
/// the initiator's odd message ids (the handshake's empty message took 0)
/// and their answers arrive as wrapper dictionaries on the root and reply
/// channels. File transfers run on streams of their own: the daemon pushes
/// the file's bytes there as plain DATA, and only window updates keep them
/// coming — the connection asks for a grant every 1 MiB consumed.
pub struct XpcSession<S: Read + Write> {
    stream: S,
    /// Bytes read from the stream that did not make a whole frame.
    buffer: Vec<u8>,
    /// Wrapper bytes a DATA frame did not complete.
    payload: Vec<u8>,
    /// Reply dictionaries read while waiting for another answer.
    replies: Vec<Xpc>,
    next_id: u64,
}

/// How long a request may wait for its answer. The stream's read timeout is
/// the pump's step, so the deadline overshoots by at most one step.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a file stream may go silent before the transfer is given up on.
const FILE_IDLE: Duration = Duration::from_secs(120);
/// The grant that keeps the daemon's file DATA flowing without one window
/// update per 16 KiB (the reference client's `WINDOW_UPDATE_THRESHOLD`).
const WINDOW_UPDATE_THRESHOLD: u32 = 1024 * 1024;

impl<S: Read + Write> XpcSession<S> {
    /// Open the session on a connected service stream.
    pub fn open(mut stream: S) -> Result<XpcSession<S>> {
        let buffer = remote_open(&mut stream)?;
        let mut session = XpcSession {
            stream,
            buffer,
            payload: Vec::new(),
            replies: Vec::new(),
            next_id: 1,
        };
        // remote_open read the daemon's opening SETTINGS and answered them;
        // those frames ride on in the buffer. Take them out so the pumps do
        // not answer the SETTINGS a second time.
        let _ = session.take_frames();
        Ok(session)
    }

    /// One request on the root channel; [`XpcSession::response`] collects
    /// its answer.
    pub fn request(&mut self, payload: Xpc) -> Result<()> {
        let id = self.next_id;
        self.next_id = (id + 1) | 1;
        let wrapper = Wrapper::request(id, payload, true);
        self.stream
            .write_all(&data_frame(ROOT, &wrapper.encode()))?;
        self.stream.flush()?;
        Ok(())
    }

    /// The next reply dictionary carrying `key`. What the daemon sends
    /// unasked (peer info) has other keys and is skipped.
    pub fn response(&mut self, key: &str) -> Result<Xpc> {
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        loop {
            for frame in self.take_frames() {
                match frame.kind {
                    Frame::Data => {
                        if frame.stream == ROOT || frame.stream == REPLY {
                            self.queue_reply(&frame.body);
                        }
                    }
                    Frame::Settings => self.ack_settings()?,
                    Frame::Rst | Frame::GoAway => {
                        return Err(Error::msg("the service closed the connection"))
                    }
                    _ => {}
                }
            }
            if let Some(at) = self.replies.iter().position(|reply| has_key(reply, key)) {
                return Ok(self.replies.remove(at));
            }
            if Instant::now() >= deadline {
                return Err(Error::msg("the service did not answer the request"));
            }
            self.fill()?;
        }
    }

    /// Open a file's transfer stream: the daemon answers with the file's
    /// bytes, plain DATA, until [`XpcSession::read_file`] has them all.
    /// Files take the even stream ids, one per index — the protocol lets the
    /// client open the server's side of a transfer directly.
    pub fn open_file(&mut self, index: u32) -> Result<()> {
        let id = (index + 1) * 2;
        self.stream.write_all(&headers_frame(id, &[], false))?;
        let open = Wrapper {
            flags: FLAG_ALWAYS_SET | FLAG_FILE_TX_STREAM_RESPONSE,
            message_id: 0,
            payload: None,
        };
        self.stream.write_all(&data_frame(id, &open.encode()))?;
        self.stream.flush()?;
        Ok(())
    }

    /// Drain `size` bytes of the file into `writer`, granting the window the
    /// daemon's DATA needs, and report progress as the bytes land. The
    /// request that opened the file rode the root channel; nothing here
    /// waits for a dictionary, so the reply dictionaries that arrive between
    /// (the peer info) only queue.
    pub fn read_file(
        &mut self,
        index: u32,
        size: u64,
        writer: &mut impl Write,
        progress: &mut dyn FnMut(u64),
    ) -> Result<()> {
        let id = (index + 1) * 2;
        let mut done = 0u64;
        let mut shown = 0u64;
        let mut window = 0u32;
        let mut idle = Instant::now();
        while done < size {
            for frame in self.take_frames() {
                match frame.kind {
                    Frame::Data if frame.stream == id => {
                        let want = std::cmp::min(frame.body.len() as u64, size - done) as usize;
                        writer.write_all(&frame.body[..want])?;
                        done += want as u64;
                        window += want as u32;
                        if window >= WINDOW_UPDATE_THRESHOLD {
                            self.grant(id, window)?;
                            window = 0;
                        }
                        // One bar tick per MiB: the bar wants motion, not a
                        // line every 64 MiB.
                        if done - shown >= 1 << 20 {
                            shown = done;
                            progress(done);
                        }
                    }
                    Frame::Data if frame.stream == ROOT || frame.stream == REPLY => {
                        self.queue_reply(&frame.body);
                    }
                    // The daemon opens streams of its own for transfers it
                    // serves; on a download their DATA carries nothing.
                    Frame::Data => {}
                    Frame::Settings => self.ack_settings()?,
                    Frame::Rst | Frame::GoAway => {
                        return Err(Error::msg(format!(
                            "the service closed the file stream at {done}/{size} bytes"
                        )))
                    }
                    _ => {}
                }
            }
            if done >= size {
                break;
            }
            if idle.elapsed() > FILE_IDLE {
                return Err(Error::msg(format!(
                    "the file stream went silent at {done}/{size} bytes"
                )));
            }
            if self.fill()? {
                idle = Instant::now();
            }
        }
        // The reference client's transfer ends with a forced grant: the daemon's own
        // bookkeeping wants the last partial batch.
        if window > 0 {
            self.grant(id, window)?;
        }
        Ok(())
    }

    /// Take the whole frames sitting in the buffer.
    fn take_frames(&mut self) -> Vec<Decoded> {
        let (frames, rest) = h2::decode(&self.buffer);
        self.buffer = rest;
        frames
    }

    /// One read into the frame buffer; `true` when bytes arrived. A timeout
    /// is not an error: the caller's deadline ends the wait.
    fn fill(&mut self) -> Result<bool> {
        let mut chunk = [0u8; 64 * 1024];
        match self.stream.read(&mut chunk) {
            Ok(0) => Err(Error::msg("the service disconnected")),
            Ok(n) => {
                self.buffer.extend_from_slice(&chunk[..n]);
                Ok(true)
            }
            Err(e) if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    /// DATA on the root/reply channels is a stream of wrappers; queue the
    /// non-empty dictionaries they carry.
    fn queue_reply(&mut self, body: &[u8]) {
        self.payload.extend_from_slice(body);
        while let Ok((wrapper, rest)) = Wrapper::decode(&self.payload) {
            self.payload = rest;
            if let Some(Xpc::Dict(entries)) = wrapper.payload {
                if !entries.is_empty() {
                    self.replies.push(Xpc::Dict(entries));
                }
            }
        }
    }

    /// The window grant for consumed file bytes: the connection and the
    /// stream both, as the daemon's own client sends them.
    fn grant(&mut self, stream: u32, amount: u32) -> Result<()> {
        self.stream.write_all(&window_update_frame(0, amount))?;
        self.stream
            .write_all(&window_update_frame(stream, amount))?;
        self.stream.flush()?;
        Ok(())
    }

    fn ack_settings(&mut self) -> Result<()> {
        self.stream.write_all(&settings_ack_frame())?;
        self.stream.flush()?;
        Ok(())
    }
}

/// Whether a dictionary carries `key`.
fn has_key(value: &Xpc, key: &str) -> bool {
    matches!(value, Xpc::Dict(entries) if entries.iter().any(|(k, _)| k == key))
}

/// RSDCheckin followed by StartService opens a lockdown shim. Developer
/// services (including debugproxy) and RemoteXPC services skip this gate.
pub fn checkin(stream: &mut Conn<'_>) -> Result<()> {
    send_plist(
        stream,
        &format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict><key>Label</key><string>{LABEL}</string><key>ProtocolVersion</key><string>2</string><key>Request</key><string>RSDCheckin</string></dict></plist>"#
        ),
    )?;
    let reply = recv_plist(stream)?;
    if plist_str(&reply, "Request") != "RSDCheckin" {
        return Err(Error::Message(
            "the service did not answer the RSD check-in".into(),
        ));
    }
    let start = recv_plist(stream)?;
    if plist_str(&start, "Request") != "StartService" {
        return Err(Error::Message(
            "the service did not announce StartService after the check-in".into(),
        ));
    }
    let description = plist_str(&start, "Error");
    if !description.is_empty() {
        return Err(Error::Message(format!(
            "the device refused the service: {description}"
        )));
    }
    Ok(())
}

/// The string behind a top-level plist key, empty when it is absent.
fn plist_str(value: &plist::Value, key: &str) -> String {
    value
        .as_dictionary()
        .and_then(|d| d.get(key))
        .and_then(|x| x.as_string())
        .unwrap_or_default()
        .to_string()
}

/// A plist framed the way the lockdown services frame them: a big-endian
/// u32 length, then the XML.
fn send_plist(stream: &mut Conn<'_>, xml: &str) -> Result<()> {
    super::send_frame(stream, xml.as_bytes())
}

fn recv_plist(stream: &mut Conn<'_>) -> Result<plist::Value> {
    super::recv_plist(stream)
}

/// Take the `Services` entry out of one XPC reply dictionary.
fn collect(payload: &Option<Xpc>, services: &mut Vec<Service>) {
    let Some(Xpc::Dict(entries)) = payload else {
        return;
    };
    for (key, value) in entries {
        if key != "Services" {
            continue;
        }
        let Xpc::Dict(items) = value else {
            continue;
        };
        for (name, spec) in items {
            let Xpc::Dict(fields) = spec else {
                continue;
            };
            let mut port = 0u16;
            let mut remote_xpc = false;
            for (field, value) in fields {
                // Measured on iPhone 13 / iOS 27.0: the entry has no
                // ServerProperties, and the port sits at the top level as
                // `Port` -- a decimal *string* ("52766"), not a number.
                match field.as_str() {
                    "Port" => match value {
                        Xpc::String(text) => {
                            port = text.parse().unwrap_or(0);
                        }
                        Xpc::UInt64(number) => {
                            port = *number as u16;
                        }
                        _ => {}
                    },
                    "Properties" | "ServerProperties" => {
                        if let Xpc::Dict(properties) = value {
                            for (p, v) in properties {
                                match p.as_str() {
                                    "Port" => {
                                        if let Xpc::UInt64(number) = v {
                                            port = *number as u16;
                                        }
                                    }
                                    // The flag that chooses the door: a
                                    // RemoteXPC service speaks HTTP/2
                                    // directly on its advertised port.
                                    "UsesRemoteXPC" => {
                                        if let Xpc::Bool(yes) = v {
                                            remote_xpc = *yes;
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            if port == 0 {
                continue;
            }
            let service = Service {
                name: name.clone(),
                port,
                remote_xpc,
            };
            if let Some(existing) = services.iter_mut().find(|s| s.name == *name) {
                *existing = service;
            } else {
                services.push(service);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_manifest_entry_names_the_remote_xpc_flag() {
        // Measured on iPhone 13 / iOS 27.0: every entry carries
        // `Properties.UsesRemoteXPC` distinguishes RemoteXPC from
        // lockdown shims. Ports are used directly in either case.
        let services = Xpc::Dict(vec![(
            "Services".into(),
            Xpc::Dict(vec![(
                "com.apple.afc.shim.remote".into(),
                Xpc::Dict(vec![
                    (
                        "Properties".into(),
                        Xpc::Dict(vec![("UsesRemoteXPC".into(), Xpc::Bool(true))]),
                    ),
                    ("Port".into(), Xpc::String("55108".into())),
                ]),
            )]),
        )]);
        let mut out = Vec::new();
        collect(&Some(services), &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].name, "com.apple.afc.shim.remote");
        assert_eq!(out[0].port, 55108);
        assert!(out[0].remote_xpc);
    }

    fn session(bytes: Vec<u8>) -> XpcSession<std::io::Cursor<Vec<u8>>> {
        XpcSession {
            stream: std::io::Cursor::new(bytes),
            buffer: Vec::new(),
            payload: Vec::new(),
            replies: Vec::new(),
            next_id: 1,
        }
    }

    #[test]
    fn a_request_and_a_file_open_ride_the_streams_the_daemon_counts_on() {
        let mut session = session(Vec::new());
        session.request(Xpc::Dict(vec![])).unwrap();
        session.open_file(1).unwrap();
        let (frames, rest) = h2::decode(&session.stream.into_inner());
        assert!(rest.is_empty());
        // The root channel's first command is message id 1, the handshake's
        // empty message having taken 0; a file's open rides the even stream
        // of its index.
        assert_eq!(frames[0].stream, ROOT);
        let (wrapper, _) = Wrapper::decode(&frames[0].body).unwrap();
        assert_eq!(wrapper.message_id, 1);
        assert_eq!(frames[1].stream, 4);
        assert_eq!(frames[2].stream, 4);
        let (open, _) = Wrapper::decode(&frames[2].body).unwrap();
        assert_eq!(
            open.flags,
            FLAG_ALWAYS_SET | FLAG_FILE_TX_STREAM_RESPONSE,
            "the open names the stream a receiving side"
        );
        assert_eq!(open.payload, None);
    }

    #[test]
    fn the_answer_lookup_skips_what_the_daemon_sends_unasked() {
        let peer_info = data_frame(
            ROOT,
            &Wrapper::request(
                0,
                Xpc::Dict(vec![(
                    "PeerInfo".into(),
                    Xpc::Dict(vec![("a".into(), Xpc::Bool(true))]),
                )]),
                false,
            )
            .encode(),
        );
        let answer = data_frame(
            REPLY,
            &Wrapper::request(
                2,
                Xpc::Dict(vec![("DSCFilePaths".into(), Xpc::UInt64(2))]),
                false,
            )
            .encode(),
        );
        let mut session = session(Vec::new());
        session.buffer = [peer_info, answer].concat();
        let Xpc::Dict(entries) = session.response("DSCFilePaths").unwrap() else {
            panic!("the answer is a dictionary");
        };
        assert_eq!(entries[0].0, "DSCFilePaths");
    }

    #[test]
    fn file_bytes_land_in_the_writer_and_the_last_window_is_granted() {
        let mut session = session(Vec::new());
        let chunk = data_frame(4, &[7u8; 8]);
        session.buffer = [chunk.clone(), chunk.clone(), chunk].concat();
        let mut out = Vec::new();
        session.read_file(1, 24, &mut out, &mut |_done| {}).unwrap();
        assert_eq!(out, vec![7u8; 24]);
        // The bytes under the threshold are granted when the file ends.
        let (frames, _) = h2::decode(&session.stream.into_inner());
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].stream, 0);
        assert_eq!(frames[1].stream, 4);
    }
}
