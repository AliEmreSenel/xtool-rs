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

use std::io::{Read, Write};
use std::time::{Duration, Instant};

use super::h2::{
    self, data_frame, headers_frame, settings_ack_frame, settings_frame, window_update_frame,
    Frame, PREFACE,
};
use super::tunnel::{Conn, Net};
use super::xpc::{handshake_dict, Wrapper, Xpc};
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
    if std::env::var("XTOOL_RSD_DEBUG").is_ok() && port != 62022 && port < 62000 {
        // A service connection: show the first bytes the service sends
        // before we speak (many speak TLS). One connect, one pump, then the
        // normal path continues.
        stream.pump_ms(600);
        let mut first = [0u8; 64];
        match stream.read(&mut first) {
            Ok(n) => eprintln!("rsd: service {port} sent {n}: {:02x?}", &first[..n]),
            Err(e) => eprintln!("rsd: service {port} read: {e}"),
        }
    }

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
    // XTOOL_RSD_DEBUG writes the opening one frame at a time and prints the
    // device's last answer between: the daemon cancels on a specific frame,
    // and that frame is what it rejects.
    let staged = std::env::var("XTOOL_RSD_DEBUG").is_ok();
    // The window numbers are the daemon's own: the reference client opens with a 16 MiB
    // stream window and a matching connection grant (`remotexpc.py:50-53`). The
    // manifest is 100 KB+ of DATA on one stream and the client never sends a
    // per-stream WINDOW_UPDATE, so a 64 KiB advertised window strands the burst
    // mid-stream: the daemon blocks, times out and cancels.
    let settings: [u8; 12] = [
        0, 3, 0, 0, 0, 100, // MAX_CONCURRENT_STREAMS 100
        0, 4, 1, 0, 0, 0, // INITIAL_WINDOW_SIZE 16777216
    ];
    let init = Wrapper {
        flags: 1,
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
    let opening: Vec<(&str, Vec<u8>)> = vec![
        ("preface", PREFACE.to_vec()),
        ("settings", settings_frame(&settings)),
        (
            "window-update",
            window_update_frame(0, 16 * 1024 * 1024 - 65535),
        ),
        ("headers#1", headers_frame(ROOT, &[], false)),
        ("init", data_frame(ROOT, &init.encode())),
        ("headers#3", headers_frame(REPLY, &[], false)),
        ("marker", data_frame(ROOT, &marker.encode())),
        (
            "init-handshake",
            data_frame(REPLY, &init_handshake.encode()),
        ),
    ];
    for (name, bytes) in opening {
        stream.write_all(&bytes)?;
        stream.flush()?;
        if staged {
            eprintln!("rsd: wrote {name} ({} B)", bytes.len());
        }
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
    if std::env::var("XTOOL_RSD_DEBUG").is_ok() {
        eprintln!("rsd: checkin reply: {reply:?}");
    }
    if plist_str(&reply, "Request") != "RSDCheckin" {
        return Err(Error::Message(
            "the service did not answer the RSD check-in".into(),
        ));
    }
    let start = recv_plist(stream)?;
    if std::env::var("XTOOL_RSD_DEBUG").is_ok() {
        eprintln!("rsd: checkin start: {start:?}");
    }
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
            if std::env::var("XTOOL_RSD_DEBUG").is_ok()
                && (services.is_empty()
                    || name.contains("afc")
                    || name.contains("installation_proxy")
                    || name.contains("debugproxy"))
            {
                // One service, whole: the port's home and type are measured,
                // not guessed (the first run printed :0 for every service).
                eprintln!("rsd: entry {name} = {spec:?}");
            }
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
}
