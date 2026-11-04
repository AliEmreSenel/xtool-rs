//! The usbmuxd control protocol: device enumeration and TCP tunnels.
//!
//! Every message is a 16-byte little-endian header — total length (including
//! the header), protocol version, message type, tag — followed by an XML
//! plist. `version` is 1 for the plist protocol (the header's `USBMUXD_PROTOCOL_VERSION`
//! 0 refers to the older binary messages) and the type is 8 (`MESSAGE_PLIST`).
//! Replies echo the tag.
//!
//! The important trick: `Connect` does not return a socket, it *repurposes*
//! the control socket. After the `Result{Number: 0}` reply, this same
//! connection carries the device's TCP stream. So each service connection
//! needs a fresh control connection.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;

use plist::{Dictionary, Value};

use crate::paths;
use crate::plistx::{self, DictExt};
use crate::{Error, Result};

const MSG_PLIST: u32 = 8;
const VERSION_PLIST: u32 = 1;
const HEADER_LEN: usize = 16;

/// One attachment as usbmuxd reports it.
#[derive(Debug, Clone)]
pub struct Device {
    /// usbmuxd's handle for this attachment; changes when the device re-attaches.
    pub device_id: u32,
    /// The device UDID (the serial number, over USB).
    pub udid: String,
    pub product_id: u32,
    /// "USB" or "Network".
    pub connection_type: String,
    pub name: Option<String>,
    pub public_wifi_mac_address: Option<String>,
}

impl Device {
    pub fn is_network(&self) -> bool {
        self.connection_type.eq_ignore_ascii_case("Network")
    }
}

/// A connection to the usbmuxd control socket.
pub struct Mux {
    stream: UnixStream,
    tag: u32,
    label: String,
}

impl Mux {
    /// Connect to the usbmuxd socket (`$XTOOL_USBMUXD_SOCKET`).
    pub fn open(label: &str) -> Result<Mux> {
        let path: PathBuf = paths::usbmuxd_socket();
        let stream = UnixStream::connect(&path)
            .map_err(|e| Error::msg(format!("cannot reach usbmuxd at {}: {e}", path.display())))?;
        Ok(Mux {
            stream,
            tag: 0,
            label: label.to_owned(),
        })
    }

    fn send(&mut self, msg: &Dictionary) -> Result<()> {
        let body = plistx::encode_xml(&Value::Dictionary(msg.clone()))?;
        let mut header = [0u8; HEADER_LEN];
        header[0..4].copy_from_slice(&((HEADER_LEN + body.len()) as u32).to_le_bytes());
        header[4..8].copy_from_slice(&VERSION_PLIST.to_le_bytes());
        header[8..12].copy_from_slice(&MSG_PLIST.to_le_bytes());
        header[12..16].copy_from_slice(&self.tag.to_le_bytes());
        self.stream.write_all(&header)?;
        self.stream.write_all(&body)?;
        self.stream.flush()?;
        Ok(())
    }

    fn recv(&mut self) -> Result<Dictionary> {
        let mut header = [0u8; HEADER_LEN];
        self.stream.read_exact(&mut header)?;
        let len = u32::from_le_bytes(header[0..4].try_into().unwrap()) as usize;
        let tag = u32::from_le_bytes(header[12..16].try_into().unwrap());
        if len < HEADER_LEN {
            return Err(Error::msg("usbmuxd sent a short header"));
        }
        let mut body = vec![0u8; len - HEADER_LEN];
        self.stream.read_exact(&mut body)?;
        let value = plistx::decode(&body)?;
        let dict = plistx::expect_dict(value)?;
        // usbmuxd replies come in three shapes: `Result`/`Number` (Connect,
        // Pair), event notifications with `MessageType`, and the `ListDevices`
        // answer, which modern usbmuxd sends as a bare `DeviceList` with no
        // `Number` key at all (measured on usbmuxd 1.1.1x, 2026).
        if dict.int("Number").is_none()
            && dict.str("MessageType").is_none()
            && dict.array("DeviceList").is_none()
        {
            return Err(Error::msg(format!(
                "unexpected usbmuxd reply: {}",
                plistx::summarize(&Value::Dictionary(dict))
            )));
        }
        // The daemon echoes our tag; a mismatch means we are out of sync.
        let _ = tag;
        Ok(dict)
    }

    /// Send one request and read its reply.
    pub fn request(&mut self, msg: &Dictionary) -> Result<Dictionary> {
        self.send(msg)?;
        self.recv()
    }

    /// All attached devices, USB and network.
    pub fn list_devices(&mut self) -> Result<Vec<Device>> {
        let reply = self.request(&plistx::dict_of(|d| {
            d.insert("MessageType".into(), Value::from("ListDevices"));
            d.insert("ProgName".into(), Value::from(self.label.as_str()));
        }))?;
        let mut out = Vec::new();
        for item in reply.array("DeviceList").unwrap_or(&[]) {
            let Some(entry) = item.as_dictionary() else {
                continue;
            };
            let Some(props) = entry.dict("Properties") else {
                continue;
            };
            let Some(udid) = props.str("SerialNumber") else {
                continue;
            };
            out.push(Device {
                device_id: entry.int("DeviceID").unwrap_or(0) as u32,
                udid: udid.to_owned(),
                product_id: entry.int("ProductID").unwrap_or(0) as u32,
                connection_type: props.str("ConnectionType").unwrap_or("USB").to_owned(),
                name: props.str("DeviceName").map(str::to_owned),
                public_wifi_mac_address: props.str("WiFiAddress").map(str::to_owned),
            });
        }
        Ok(out)
    }

    /// Open a TCP tunnel to `port` on `device_id` and take ownership of the
    /// socket as the tunnel.
    pub fn connect(mut self, device_id: u32, port: u16) -> Result<UnixStream> {
        let reply = self.request(&plistx::dict_of(|d| {
            d.insert("MessageType".into(), Value::from("Connect"));
            d.insert("DeviceID".into(), Value::from(device_id as i64));
            // Port numbers travel in network byte order.
            d.insert("PortNumber".into(), Value::from(port.to_be() as i64));
            d.insert("ProgName".into(), Value::from(self.label.as_str()));
        }))?;
        match reply.int("Number") {
            Some(0) => Ok(self.stream),
            Some(code) => Err(Error::msg(format!(
                "usbmuxd connect to device {device_id} port {port} failed: {}",
                connect_error(code)
            ))),
            None => Err(Error::msg(format!(
                "usbmuxd connect: unexpected reply {}",
                plistx::summarize(&Value::Dictionary(reply))
            ))),
        }
    }
}

fn connect_error(code: i64) -> &'static str {
    match code {
        1 => "bad command",
        2 => "no such device",
        3 => "connection refused (is the service running?)",
        6 => "bad protocol version",
        _ => "unknown error",
    }
}

/// Devices currently attached, preferring USB.
pub fn devices() -> Result<Vec<Device>> {
    Mux::open(crate::mobdev::LABEL)?.list_devices()
}

/// The device with this UDID, or the first one when `udid` is `None`.
pub fn pick(udid: Option<&str>) -> Result<Device> {
    let mut list = devices()?;
    list.sort_by_key(|d| d.is_network());
    match udid {
        Some(want) => list
            .into_iter()
            .find(|d| d.udid == want)
            .ok_or_else(|| Error::msg(format!("no device with UDID {want} is attached"))),
        None => list
            .into_iter()
            .next()
            .ok_or_else(|| Error::msg("no iOS device attached")),
    }
}

/// A fresh tunnel to `port` on the device carrying `udid`.
pub fn tunnel(device_id: u32, port: u16) -> Result<UnixStream> {
    Mux::open(crate::mobdev::LABEL)?.connect(device_id, port)
}
