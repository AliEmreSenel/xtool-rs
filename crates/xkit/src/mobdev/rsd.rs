//! The RemoteXPC handshake on the RSD port, and the manifest behind it.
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
//! (`ServerProperties.Port`). Each frame's DATA on stream 1 is one wrapper,
//! and the wrappers concatenate: parse what decodes, keep the rest.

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

/// One service from the manifest: its name and the port it lives on.
#[derive(Debug, Clone)]
pub struct Service {
    pub name: String,
    pub port: u16,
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
            stream.pump_ms(150);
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
    let handshake = Wrapper::request(1, handshake_dict(peer_uuid), false);
    stream.write_all(&data_frame(ROOT, &handshake.encode()))?;
    stream.flush()?;

    // The manifest arrives as a burst of dictionaries; the burst ends when
    // the device goes quiet.
    let mut xpc = Vec::new();
    let mut services = Vec::new();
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

/// The RSD gate every lockdown-style service socket wants first
/// (the reference client `remote_service_discovery.py:327-360`): the check-in plist, the
/// answer, and the `StartService` announcement that follows. Only after
/// this does the service's own protocol (AFC, and so the crash reports)
/// start answering.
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
    stream.write_all(&(xml.len() as u32).to_be_bytes())?;
    stream.write_all(xml.as_bytes())?;
    stream.flush()?;
    Ok(())
}

fn recv_plist(stream: &mut Conn<'_>) -> Result<plist::Value> {
    let mut head = [0u8; 4];
    stream.read_exact(&mut head)?;
    let len = u32::from_be_bytes(head) as usize;
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body)?;
    plist::Value::from_reader(std::io::Cursor::new(body))
        .map_err(|e| Error::Message(format!("the service sent no plist: {e}")))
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
            if std::env::var("XTOOL_RSD_DEBUG").is_ok() && services.is_empty() {
                // One service, whole: the port's home and type are measured,
                // not guessed (the first run printed :0 for every service).
                eprintln!("rsd: entry {name} = {spec:?}");
            }
            let mut port = 0u16;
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
                    "ServerProperties" => {
                        if let Xpc::Dict(properties) = value {
                            for (p, v) in properties {
                                if p == "Port" {
                                    if let Xpc::UInt64(number) = v {
                                        port = *number as u16;
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            services.push(Service {
                name: name.clone(),
                port,
            });
        }
    }
}
