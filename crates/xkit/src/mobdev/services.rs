//! Device services: AFC (files), installation_proxy (apps), mobile_image_mounter
//! (developer disk images), misagent (provisioning profiles), debugserver
//! (launch/attach) and house_arrest (app containers).
//!
//! Each type owns one service stream and speaks its service's protocol:
//! plist-framed for the first four, raw GDB packets for debugserver, AFC's own
//! binary framing for files.

use std::io::{Read, Write};

use plist::{Dictionary, Value};

use crate::plistx::{self, DictExt};
use crate::{Error, Result};

use super::lockdown::Lockdown;
use super::{
    Stream, SVC_AFC, SVC_COREDEVICE_PROXY, SVC_HOUSE_ARREST, SVC_IMAGE_MOUNTER, SVC_INSTALLATION,
    SVC_MISAGENT, SVC_SYSLOG,
};

/// AFC's packet magic.
const AFC_MAGIC: &[u8; 8] = b"CFA6LPAA";
const AFC_HEADER_LEN: usize = 40;

mod afc_op {
    pub const STATUS: u64 = 0x01;
    pub const DATA: u64 = 0x02;
    pub const READ_DIR: u64 = 0x03;
    pub const REMOVE_PATH: u64 = 0x08;
    pub const MAKE_DIR: u64 = 0x09;
    pub const GET_FILE_INFO: u64 = 0x0A;
    pub const GET_DEVINFO: u64 = 0x0B;
    pub const FILE_OPEN: u64 = 0x0D;
    pub const FILE_OPEN_RES: u64 = 0x0E;
    pub const FILE_WRITE: u64 = 0x10;
    pub const FILE_CLOSE: u64 = 0x14;
    pub const REMOVE_PATH_AND_CONTENTS: u64 = 0x22;
}

mod afc_mode {
    pub const RDONLY: u64 = 1;
    pub const WRONLY: u64 = 3;
}

/// The AFC filesystem (the device's root as the service exposes it).
pub struct Afc {
    stream: Stream,
    seq: u64,
}

impl Afc {
    pub fn start(client: &mut Lockdown) -> Result<Afc> {
        Ok(Afc {
            stream: client.start_service(SVC_AFC, false)?,
            seq: 0,
        })
    }

    fn send(&mut self, op: u64, payload: &[u8]) -> Result<()> {
        self.seq += 1;
        let mut packet = Vec::with_capacity(AFC_HEADER_LEN + payload.len());
        packet.extend_from_slice(AFC_MAGIC);
        // entire_length, this_length, packet_num, operation — all u64 LE.
        let entire = (AFC_HEADER_LEN + payload.len()) as u64;
        packet.extend_from_slice(&entire.to_le_bytes());
        packet.extend_from_slice(&(payload.len() as u64).to_le_bytes());
        packet.extend_from_slice(&self.seq.to_le_bytes());
        packet.extend_from_slice(&op.to_le_bytes());
        packet.extend_from_slice(payload);
        super::write_all(&mut self.stream, &packet)
    }

    /// Send a request and read the reply: `(operation, payload)`.
    fn request(&mut self, op: u64, payload: &[u8]) -> Result<(u64, Vec<u8>)> {
        self.send(op, payload)?;
        let mut header = [0u8; AFC_HEADER_LEN];
        super::read_exact(&mut self.stream, &mut header)?;
        if &header[0..8] != AFC_MAGIC {
            return Err(Error::msg("device sent a malformed AFC header"));
        }
        let entire = u64::from_le_bytes(header[8..16].try_into().unwrap());
        let this = u64::from_le_bytes(header[16..24].try_into().unwrap());
        let reply_op = u64::from_le_bytes(header[32..40].try_into().unwrap());
        if this < AFC_HEADER_LEN as u64 || entire < this {
            return Err(Error::msg("device sent an impossible AFC packet length"));
        }
        let mut body = vec![0u8; (entire - AFC_HEADER_LEN as u64) as usize];
        if !body.is_empty() {
            super::read_exact(&mut self.stream, &mut body)?;
        }
        Ok((reply_op, body))
    }

    /// A successful reply, with its payload. Errors become [`Error::msg`].
    fn payload(&mut self, op: u64, request: &[u8]) -> Result<Vec<u8>> {
        let (reply_op, body) = self.request(op, request)?;
        match reply_op {
            afc_op::STATUS if body.first().map(|_| true).unwrap_or(false) => {
                let code = u64::from_le_bytes(body[0..8].try_into().unwrap());
                if code == 0 {
                    Ok(Vec::new())
                } else {
                    Err(Error::msg(format!(
                        "AFC error {code} ({}); op {op:#x}",
                        afc_error(code)
                    )))
                }
            }
            afc_op::STATUS => Ok(Vec::new()),
            afc_op::DATA | afc_op::FILE_OPEN_RES => Ok(body),
            other => Err(Error::msg(format!(
                "AFC op {op:#x} answered with op {other:#x}"
            ))),
        }
    }

    /// Directory entries, excluding "." and "..".
    pub fn read_dir(&mut self, path: &str) -> Result<Vec<String>> {
        let body = self.payload(afc_op::READ_DIR, path_bytes(path))?;
        Ok(split_nul(&body)
            .into_iter()
            .filter(|e| e != "." && e != "..")
            .collect())
    }

    /// `GetDeviceInfo` as key/value pairs.
    pub fn dev_info(&mut self) -> Result<Vec<(String, String)>> {
        let body = self.payload(afc_op::GET_DEVINFO, &[])?;
        let parts = split_nul(&body);
        let mut out = Vec::new();
        for pair in parts.chunks(2) {
            if pair.len() == 2 {
                out.push((pair[0].clone(), pair[1].clone()));
            }
        }
        Ok(out)
    }

    pub fn make_dir(&mut self, path: &str) -> Result<()> {
        self.payload(afc_op::MAKE_DIR, path_bytes(path)).map(|_| ())
    }

    pub fn remove(&mut self, path: &str) -> Result<()> {
        self.payload(afc_op::REMOVE_PATH, path_bytes(path))
            .map(|_| ())
    }

    pub fn remove_all(&mut self, path: &str) -> Result<()> {
        self.payload(afc_op::REMOVE_PATH_AND_CONTENTS, path_bytes(path))
            .map(|_| ())
    }

    pub fn exists(&mut self, path: &str) -> Result<bool> {
        match self.payload(afc_op::GET_FILE_INFO, path_bytes(path)) {
            Ok(_) => Ok(true),
            Err(e) if e.to_string().contains("ObjectNotFound") => Ok(false),
            Err(e) => Err(e),
        }
    }

    pub fn read_file(&mut self, path: &str) -> Result<Vec<u8>> {
        let handle = self.open(path, afc_mode::RDONLY)?;
        let mut out = Vec::new();
        let buf = vec![0u8; 1 << 20];
        loop {
            let mut payload = Vec::with_capacity(8 + 8);
            payload.extend_from_slice(&handle.to_le_bytes());
            payload.extend_from_slice(&(buf.len() as u64).to_le_bytes());
            // FILE_READ: 0x0F, payload is handle + length.
            let (op, body) = self.request(0x0F, &payload)?;
            match op {
                afc_op::DATA => {
                    out.extend_from_slice(&body);
                    if body.len() < buf.len() {
                        break;
                    }
                }
                afc_op::STATUS => break,
                other => {
                    let _ = self.close(handle);
                    return Err(Error::msg(format!("AFC read answered with op {other:#x}")));
                }
            }
        }
        self.close(handle)?;
        Ok(out)
    }

    /// Write `data` to `path`, truncating. Streams in 32 KB writes, the size
    /// the device's default socket block allows.
    pub fn write_file(&mut self, path: &str, data: &[u8]) -> Result<()> {
        let handle = self.open(path, afc_mode::WRONLY)?;
        const CHUNK: usize = 1 << 15;
        for chunk in data.chunks(CHUNK) {
            let mut payload = Vec::with_capacity(8 + chunk.len());
            payload.extend_from_slice(&handle.to_le_bytes());
            payload.extend_from_slice(chunk);
            // FILE_WRITE answers with a zero-length body plus a status.
            self.request_write(afc_op::FILE_WRITE, &payload)?;
        }
        self.close(handle)
    }

    fn request_write(&mut self, op: u64, payload: &[u8]) -> Result<()> {
        // The reply for a write is a status packet with no payload.
        let (reply_op, body) = self.request(op, payload)?;
        match reply_op {
            afc_op::STATUS => {
                if body.is_empty() {
                    return Ok(());
                }
                let code = u64::from_le_bytes(body[0..8].try_into().unwrap());
                if code == 0 {
                    Ok(())
                } else {
                    Err(Error::msg(format!(
                        "AFC error {code} ({})",
                        afc_error(code)
                    )))
                }
            }
            afc_op::DATA => Ok(()),
            other => Err(Error::msg(format!("AFC write answered with op {other:#x}"))),
        }
    }

    fn open(&mut self, path: &str, mode: u64) -> Result<u64> {
        let mut payload = Vec::with_capacity(8 + path.len() + 1);
        payload.extend_from_slice(&mode.to_le_bytes());
        payload.extend_from_slice(path_bytes(path));
        let body = self.payload(afc_op::FILE_OPEN, &payload)?;
        if body.len() < 8 {
            return Err(Error::msg("AFC file open returned no handle"));
        }
        Ok(u64::from_le_bytes(body[0..8].try_into().unwrap()))
    }

    fn close(&mut self, handle: u64) -> Result<()> {
        self.payload(afc_op::FILE_CLOSE, &handle.to_le_bytes())
            .map(|_| ())
    }
}

fn path_bytes(path: &str) -> &[u8] {
    // The NUL terminator is appended by the callers that need it.
    path.as_bytes()
}

fn split_nul(data: &[u8]) -> Vec<String> {
    data.split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect()
}

fn afc_error(code: u64) -> &'static str {
    match code {
        2 => "ObjectIsDir",
        3 => "PermDenied",
        4 => "ServiceNotConnected",
        5 => "OpTimeout",
        6 => "TooMuchData",
        7 => "EndOfData",
        8 => "OpNotSupported",
        9 => "ObjectExists",
        10 => "ObjectBusy",
        11 => "NoSpaceLeft",
        12 => "OpWouldBlock",
        13 => "IoError",
        14 => "OpInterrupted",
        15 => "OpInProgress",
        16 => "InternalError",
        17 => "MuxError",
        18 => "NoMem",
        19 => "NotEnoughData",
        20 => "DirNotEmpty",
        21 => "ObjectNotFound",
        _ => "UnknownError",
    }
}

/// installation_proxy: install, uninstall, browse and lookup apps.
///
/// The protocol is the plist loop, and it runs over both streams that
/// reach the service: lockdownd's [`Stream`] and the tunnel's `Conn` of
/// the manifest's `…installation_proxy.shim.remote` port.
pub struct InstallationProxy<S = Stream> {
    stream: S,
}

impl InstallationProxy {
    pub fn start(client: &mut Lockdown) -> Result<InstallationProxy> {
        Ok(InstallationProxy {
            stream: client.start_service(SVC_INSTALLATION, false)?,
        })
    }
}

impl<S: Read + Write> InstallationProxy<S> {
    /// The service on a raw stream: the tunnel's Conn of its shim port.
    pub fn over(stream: S) -> InstallationProxy<S> {
        InstallationProxy { stream }
    }

    fn send(&mut self, command: &Dictionary) -> Result<()> {
        // The command as binary plist: the reference client's `send_plist` writes
        // `plist.dumps(data)`, which defaults to FMT.BINARY, and the tunnel
        // shim's daemon closes the stream unread on an XML command
        // (measured: Install as XML gets no reply at all). The framing --
        // the big-endian length, then the payload -- is the same.
        let mut bytes = Vec::new();
        Value::Dictionary(command.clone())
            .to_writer_binary(&mut bytes)
            .map_err(|e| Error::Message(format!("the command does not encode: {e}")))?;
        super::send_frame(&mut self.stream, &bytes)
    }

    /// Run a command, calling `status` for every progress reply, until the
    /// device reports Complete.
    fn perform(&mut self, command: &Dictionary, mut status: impl FnMut(&Dictionary)) -> Result<()> {
        if std::env::var("XTOOL_RSD_DEBUG").is_ok() {
            // The exact command the daemon stops answering (measured:
            // Install as XML gets no reply at all).
            let xml = crate::plistx::encode_xml(&Value::Dictionary(command.clone()))?;
            eprintln!("inst: request {}", String::from_utf8_lossy(&xml));
        }
        self.send(command)?;
        loop {
            let reply = match super::recv_plist(&mut self.stream) {
                Ok(reply) => reply,
                // Measured on iPhone 13 / iOS 27.0: installation_proxy
                // closes the connection without a word on a package it
                // refuses (the probe appex); one it can read answers an
                // Error plist. The close is the refusal -- name it.
                Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                    return Err(Error::Message(
                        "the device refused the package and closed the install".into(),
                    ));
                }
                Err(e) => return Err(e),
            };
            let dict = plistx::expect_dict(reply)?;
            match dict.str("Status").unwrap_or("") {
                "Complete" => return Ok(()),
                "" => {
                    if let Some(name) = dict.str("Error") {
                        let description = dict
                            .str("ErrorDescription")
                            .unwrap_or("no description")
                            .to_owned();
                        return Err(super::device_error(name.to_owned(), description));
                    }
                    status(&dict);
                }
                other => {
                    status(&dict);
                    let _ = other;
                }
            }
        }
    }

    /// Every app the device knows about.
    pub fn browse(&mut self) -> Result<Vec<Dictionary>> {
        self.send(&plistx::dict_of(|d| {
            d.insert("Command".into(), Value::from("Browse"));
        }))?;
        let mut apps = Vec::new();
        loop {
            let reply = super::recv_plist(&mut self.stream)?;
            let dict = plistx::expect_dict(reply)?;
            // iOS 27.0 streams the list in chunks under `CurrentList`
            // (measured: CurrentIndex/CurrentAmount/CurrentList, Status
            // BrowsingApplications, then Status Complete); older firmware
            // answers with one `AppList`.
            let list = dict.array("AppList").or_else(|| dict.array("CurrentList"));
            if let Some(list) = list {
                for item in list {
                    if let Some(d) = item.as_dictionary() {
                        apps.push(d.clone());
                    }
                }
            }
            match dict.str("Status").unwrap_or("") {
                "Complete" => return Ok(apps),
                "" => {
                    if let Some(name) = dict.str("Error") {
                        let description = dict
                            .str("ErrorDescription")
                            .unwrap_or("no description")
                            .to_owned();
                        return Err(super::device_error(name.to_owned(), description));
                    }
                }
                _ => {}
            }
        }
    }

    /// `Lookup` for one bundle id (or all apps when `None`).
    pub fn lookup(&mut self, bundle_id: Option<&str>) -> Result<Dictionary> {
        self.send(&plistx::dict_of(|d| {
            d.insert("Command".into(), Value::from("Lookup"));
            if let Some(bundle_id) = bundle_id {
                d.insert(
                    "ClientOptions".into(),
                    plistx::dict_with(|o| {
                        o.insert(
                            "BundleIDs".into(),
                            Value::Array(vec![Value::from(bundle_id)]),
                        );
                    }),
                );
            }
        }))?;
        loop {
            let reply = super::recv_plist(&mut self.stream)?;
            let dict = plistx::expect_dict(reply)?;
            if let Some(apps) = dict.dict("LookupResult") {
                return Ok(apps.clone());
            }
            if let Some(name) = dict.str("Error") {
                let description = dict
                    .str("ErrorDescription")
                    .unwrap_or("no description")
                    .to_owned();
                return Err(super::device_error(name.to_owned(), description));
            }
            if dict.str("Status").unwrap_or("") == "Complete" {
                return Ok(Dictionary::new());
            }
        }
    }

    /// Install an `.ipa` already uploaded to the device.
    pub fn install(&mut self, device_path: &str, status: impl FnMut(&Dictionary)) -> Result<()> {
        self.perform(
            &plistx::dict_of(|d| {
                d.insert("Command".into(), Value::from("Install"));
                // The reference client's `send_package` always sends the options dictionary
                // with the command (`installation_proxy.py:350-356`), empty
                // when the caller passed none.
                d.insert("ClientOptions".into(), Value::Dictionary(Dictionary::new()));
                d.insert("PackagePath".into(), Value::from(device_path));
            }),
            status,
        )
    }

    pub fn uninstall(&mut self, bundle_id: &str) -> Result<()> {
        self.perform(
            &plistx::dict_of(|d| {
                d.insert("Command".into(), Value::from("Uninstall"));
                d.insert("ApplicationIdentifier".into(), Value::from(bundle_id));
            }),
            |_| {},
        )
    }

    /// The app's bundle path on the device, e.g.
    /// `/private/var/containers/Bundle/Application/<UUID>/App.app`.
    pub fn app_path(&mut self, bundle_id: &str) -> Result<String> {
        let apps = self.lookup(Some(bundle_id))?;
        let app = apps
            .get(bundle_id)
            .and_then(|v| v.as_dictionary())
            .ok_or_else(|| Error::msg(format!("{bundle_id} is not installed")))?;
        app.str("Path")
            .map(str::to_owned)
            .ok_or_else(|| Error::msg(format!("{bundle_id} has no bundle path")))
    }
}

/// Where an `.ipa` is staged on the device before installation. Xtool uses
/// `/PublicStaging` (AFC's root), which installation_proxy can read; the
/// staged file keeps the `.ipa` suffix of the reference client's own staging names
/// (`/PublicStaging/the reference client/<uuid>.ipa`).
pub const STAGING_DIR: &str = "/PublicStaging";
pub const STAGING_FILE: &str = "/PublicStaging/XTool-App.ipa";

/// mobile_image_mounter: developer disk images and the developer mode flag.
pub struct ImageMounter {
    stream: Stream,
}

impl ImageMounter {
    pub fn start(client: &mut Lockdown) -> Result<ImageMounter> {
        Ok(ImageMounter {
            stream: client.start_service(SVC_IMAGE_MOUNTER, false)?,
        })
    }

    fn command(&mut self, command: &Dictionary) -> Result<Dictionary> {
        self.stream
            .send_plist(&Value::Dictionary(command.clone()))?;
        let reply = self.stream.recv_plist()?;
        self.stream.check_result(reply)
    }

    /// The signature of a mounted image of this type, when one is mounted.
    pub fn lookup(&mut self, image_type: &str) -> Result<Option<Vec<u8>>> {
        let reply = self.command(&plistx::dict_of(|d| {
            d.insert("Command".into(), Value::from("LookupImage"));
            d.insert("ImageType".into(), Value::from(image_type));
        }))?;
        Ok(reply.data("ImageSignature").map(|d| d.to_vec()))
    }

    /// Upload an image. `signature` is the device's own signature file.
    pub fn upload(&mut self, image_type: &str, signature: &[u8], image: &[u8]) -> Result<()> {
        self.stream
            .send_plist(&Value::Dictionary(plistx::dict_of(|d| {
                d.insert("Command".into(), Value::from("ReceiveBytes"));
                d.insert("ImageSignature".into(), Value::Data(signature.to_vec()));
                d.insert("ImageSize".into(), Value::from(image.len() as i64));
                d.insert("ImageType".into(), Value::from(image_type));
            })))?;
        let ack = self.stream.recv_plist()?;
        let ack = self.stream.check_result(ack)?;
        if ack.str("Status").unwrap_or("") != "ReceiveBytesAck" {
            return Err(Error::msg(format!(
                "device did not accept the image upload: {}",
                plistx::summarize(&Value::Dictionary(ack))
            )));
        }
        super::write_all(&mut self.stream, image)?;
        let done = self.stream.recv_plist()?;
        let done = self.stream.check_result(done)?;
        if done.str("Status").unwrap_or("") != "Complete" {
            return Err(Error::msg(format!(
                "image upload did not complete: {}",
                plistx::summarize(&Value::Dictionary(done))
            )));
        }
        Ok(())
    }

    /// Mount an image that has been uploaded.
    pub fn mount(&mut self, image_path: &str, signature: &[u8], image_type: &str) -> Result<()> {
        let reply = self.command(&plistx::dict_of(|d| {
            d.insert("Command".into(), Value::from("MountImage"));
            d.insert("ImagePath".into(), Value::from(image_path));
            d.insert("ImageSignature".into(), Value::Data(signature.to_vec()));
            d.insert("ImageType".into(), Value::from(image_type));
        }))?;
        match reply.str("Status").unwrap_or("") {
            "Complete" => Ok(()),
            other => Err(Error::msg(format!(
                "mount failed: {} {}",
                other,
                reply.str("Message").unwrap_or("")
            ))),
        }
    }

    /// Mount `image` (with its `signature`) as a developer disk image when the
    /// device does not already have one mounted.
    pub fn mount_developer_if_needed(
        &mut self,
        image: &[u8],
        signature: &[u8],
    ) -> Result<MountOutcome> {
        if self.lookup(DDI_TYPE)?.is_some() {
            return Ok(MountOutcome::AlreadyMounted);
        }
        self.upload(DDI_TYPE, signature, image)?;
        self.mount(
            "/System/Library/Developer/DeveloperDiskImage.dmg",
            signature,
            DDI_TYPE,
        )?;
        Ok(MountOutcome::Mounted)
    }

    pub fn unmount(&mut self, mount_path: &str) -> Result<()> {
        self.command(&plistx::dict_of(|d| {
            d.insert("Command".into(), Value::from("UnmountImage"));
            d.insert("MountPath".into(), Value::from(mount_path));
        }))?;
        Ok(())
    }

    /// iOS 16+ developer mode.
    pub fn developer_mode(&mut self) -> Result<bool> {
        let reply = self.command(&plistx::dict_of(|d| {
            d.insert("Command".into(), Value::from("QueryDeveloperModeStatus"));
        }))?;
        Ok(reply
            .get("DeveloperModeStatus")
            .and_then(|v| v.as_boolean())
            .unwrap_or(false))
    }
}

/// The image type Xtool mounts.
pub const DDI_TYPE: &str = "Developer";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MountOutcome {
    Mounted,
    AlreadyMounted,
}

/// misagent: provisioning profile install/copy/remove.
pub struct MisAgent {
    stream: Stream,
}

impl MisAgent {
    pub fn start(client: &mut Lockdown) -> Result<MisAgent> {
        Ok(MisAgent {
            stream: client.start_service(SVC_MISAGENT, true)?,
        })
    }

    fn command(&mut self, command: &Dictionary) -> Result<Dictionary> {
        self.stream
            .send_plist(&Value::Dictionary(command.clone()))?;
        let reply = self.stream.recv_plist()?;
        self.stream.check_result(reply)
    }

    /// Install a `.mobileprovision`.
    pub fn install(&mut self, profile: &[u8]) -> Result<()> {
        let reply = self.command(&plistx::dict_of(|d| {
            d.insert("MessageType".into(), Value::from("Install"));
            d.insert("Profile".into(), Value::Data(profile.to_vec()));
            d.insert("ProfileType".into(), Value::from("Provisioning"));
        }))?;
        status_ok(&reply)
    }

    /// Every installed provisioning profile, as raw `.mobileprovision` bytes.
    pub fn copy(&mut self) -> Result<Vec<Vec<u8>>> {
        let reply = self.command(&plistx::dict_of(|d| {
            d.insert("MessageType".into(), Value::from("Copy"));
            d.insert("ProfileType".into(), Value::from("Provisioning"));
        }))?;
        status_ok(&reply)?;
        Ok(reply
            .array("Profile")
            .unwrap_or(&[])
            .iter()
            .filter_map(|v| v.as_data().map(|d| d.to_vec()))
            .collect())
    }

    pub fn remove(&mut self, uuid: &str) -> Result<()> {
        let reply = self.command(&plistx::dict_of(|d| {
            d.insert("MessageType".into(), Value::from("Remove"));
            d.insert("ProfileUUID".into(), Value::from(uuid));
            d.insert("ProfileType".into(), Value::from("Provisioning"));
        }))?;
        status_ok(&reply)
    }
}

fn status_ok(reply: &Dictionary) -> Result<()> {
    match reply.int("Status").unwrap_or(-1) {
        0 => Ok(()),
        code => Err(Error::msg(format!(
            "misagent rejected the request (status {code})"
        ))),
    }
}

/// debugserver: launch and attach, over the GDB remote serial protocol.
pub struct DebugServer {
    stream: Stream,
    ack: bool,
}

impl DebugServer {
    /// Prefer the TLS-wrapped DVT proxy, fall back to the plain service.
    pub fn start(client: &mut Lockdown) -> Result<DebugServer> {
        let stream = client.start_debugserver()?;
        Ok(DebugServer { stream, ack: true })
    }

    /// Send `$packet#checksum`, read the reply, acknowledge it.
    pub fn command(&mut self, packet: &str) -> Result<String> {
        let checksum: u8 = packet.bytes().fold(0u8, |acc, b| acc.wrapping_add(b));
        let mut out = format!("${packet}#{checksum:02X}");
        // debugserver wants the packet framed with `$…#`, no trailing newline.
        super::write_all(&mut self.stream, out.as_bytes())?;
        out.clear();
        out.push_str(&self.receive()?);
        Ok(out)
    }

    /// Read one `$…#xx` packet.
    fn receive(&mut self) -> Result<String> {
        let mut byte = [0u8; 1];
        if self.ack {
            self.stream.read_exact(&mut byte)?;
            if byte[0] == b'+' {
                // acknowledgement of our previous packet; the payload follows
            } else if byte[0] != b'$' {
                return Err(Error::msg(format!(
                    "debugserver sent an unexpected byte {:#04x}",
                    byte[0]
                )));
            }
        }
        if self.ack {
            self.stream.read_exact(&mut byte)?;
        }
        if byte[0] != b'$' {
            return Err(Error::msg("debugserver packet does not start with $"));
        }
        let mut body = Vec::new();
        loop {
            self.stream.read_exact(&mut byte)?;
            if byte[0] == b'#' {
                break;
            }
            body.push(byte[0]);
        }
        let mut checksum = [0u8; 2];
        self.stream.read_exact(&mut checksum)?;
        if self.ack {
            self.stream.write_all(b"+")?;
            self.stream.flush()?;
        }
        let text = String::from_utf8_lossy(&body).into_owned();
        let _ = checksum;
        Ok(text)
    }

    /// Ask for a 1 KB packet size, like Xtool's Debugger.
    pub fn set_max_packet_size(&mut self) -> Result<()> {
        self.command("qSupported:qRelaxPacketInfo+#")?;
        Ok(())
    }

    /// Tell debugserver what to exec: `argv[0]` is the executable.
    pub fn set_argv(&mut self, argv: &[String]) -> Result<()> {
        let mut packet = String::from("A");
        for (idx, arg) in argv.iter().enumerate() {
            let hex = arg
                .as_bytes()
                .iter()
                .map(|b| format!("{b:02X}"))
                .collect::<String>();
            packet.push_str(&format!(",{},{},", arg.len() * 2, idx));
            packet.push_str(&hex);
        }
        let reply = self.command(&packet)?;
        if reply != "OK" {
            return Err(Error::msg(format!(
                "debugserver rejected the launch arguments: {reply}"
            )));
        }
        Ok(())
    }

    /// Launch the app: set argv, wait for the launch, detach so it keeps
    /// running without us.
    pub fn launch(&mut self, argv: &[String]) -> Result<()> {
        self.set_argv(argv)?;
        let reply = self.command("qLaunchSuccess")?;
        if reply != "OK" {
            return Err(Error::msg(format!(
                "the app did not launch (debugserver said {reply})"
            )));
        }
        let _ = self.command("D");
        Ok(())
    }

    /// Attach to a process by name and immediately detach, which is what
    /// Xtool's Debugger does to wake a suspended launch.
    pub fn attach(&mut self, process: &str) -> Result<()> {
        loop {
            let reply = self.command(&format!("vAttachWait;{process}"))?;
            if !reply.is_empty() {
                break;
            }
        }
        let _ = self.command("D");
        Ok(())
    }

    /// Launch `bundle_id`'s executable: look it up, then run it under
    /// debugserver and detach.
    pub fn launch_app(client: &mut Lockdown, bundle_id: &str, args: &[String]) -> Result<()> {
        let mut inst = InstallationProxy::start(client)?;
        let path = inst.app_path(bundle_id)?;
        let executable = format!(
            "{path}/{}",
            std::path::Path::new(&path)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        );
        let mut argv = vec![executable];
        argv.extend(args.iter().cloned());
        let mut server = DebugServer::start(client)?;
        server.launch(&argv)
    }
}

/// house_arrest: reach an app's Documents/Bundle container over AFC-style
/// file service.
pub struct HouseArrest {
    stream: Stream,
}

impl HouseArrest {
    pub fn start(client: &mut Lockdown) -> Result<HouseArrest> {
        Ok(HouseArrest {
            stream: client.start_service(SVC_HOUSE_ARREST, false)?,
        })
    }

    /// `VendDocuments` for one app: the device hands back an AFC stream.
    pub fn vend_documents(&mut self, bundle_id: &str) -> Result<Afc> {
        self.stream
            .send_plist(&Value::Dictionary(plistx::dict_of(|d| {
                d.insert("Command".into(), Value::from("VendDocuments"));
                d.insert("Identifier".into(), Value::from(bundle_id));
            })))?;
        let reply = self.stream.recv_plist()?;
        self.stream.check_result(reply)?;
        // The same stream turns into AFC from here on.
        Ok(Afc {
            stream: std::mem::replace(&mut self.stream, Stream::Closed),
            seq: 0,
        })
    }
}

/// syslog_relay: the device's system log as a byte stream. Crash reports are
/// announced here as text lines. The relay takes no request; it streams from
/// the moment the service starts (measured on iOS 27.0).
pub struct Syslog {
    stream: Stream,
}

/// `CDTunnel` frame magic. A frame is the magic, a big-endian u16 body length,
/// then the body.
const CDTUNNEL_MAGIC: &[u8; 8] = b"CDTunnel";

/// The MTU the TCP tunnel asks for (`RemotePairingTcpTunnel.REQUESTED_MTU`).
const REQUESTED_MTU: u16 = 16000;

/// What the tunnel handshake promises: the two ends of the link and the
/// RemoteServiceDiscovery port on the device end.
#[derive(Debug, PartialEq, Eq)]
pub struct TunnelParams {
    /// The device's IPv6 address inside the tunnel.
    pub server_address: String,
    /// The port RSD listens on, at that address.
    pub server_rsd_port: u16,
    /// The address the host takes inside the tunnel.
    pub client_address: String,
    /// The tunnel's MTU.
    pub mtu: u16,
}

/// CoreDeviceProxy: the entry point to the tunnel iOS 17+ moved the developer
/// services behind. Its stream speaks `CDTunnel` frames until the handshake,
/// then raw IPv6 packets.
pub struct Tunnel {
    stream: Stream,
}

impl Tunnel {
    /// The service is TLS-wrapped (measured: `EnableServiceSSL: true`), which
    /// `start_service` applies on its own.
    pub fn start(client: &mut Lockdown) -> Result<Tunnel> {
        Ok(Tunnel {
            stream: client.start_service(SVC_COREDEVICE_PROXY, true)?,
        })
    }

    /// Hand the stream over: after the handshake it carries IPv6 packets, and
    /// the tunnel's own stack takes it from here.
    pub fn into_stream(self) -> Stream {
        self.stream
    }

    /// Ask for the tunnel. After this the stream carries IPv6 packets, one per
    /// read; the endpoint sizes them, so a frame is never coalesced.
    pub fn handshake(&mut self) -> Result<TunnelParams> {
        let request = format!(r#"{{"type":"clientHandshakeRequest","mtu":{REQUESTED_MTU}}}"#);
        super::write_all(&mut self.stream, &cdtunnel_frame(request.as_bytes()))?;
        let mut header = [0u8; 10];
        super::read_exact(&mut self.stream, &mut header)?;
        if &header[..8] != CDTUNNEL_MAGIC {
            return Err(Error::msg(
                "the tunnel service answered with something that is not a CDTunnel frame",
            ));
        }
        let len = u16::from_be_bytes([header[8], header[9]]) as usize;
        let mut body = vec![0u8; len];
        super::read_exact(&mut self.stream, &mut body)?;
        parse_handshake(&body)
    }
}

fn cdtunnel_frame(body: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(CDTUNNEL_MAGIC.len() + 2 + body.len());
    frame.extend_from_slice(CDTUNNEL_MAGIC);
    frame.extend_from_slice(&(body.len() as u16).to_be_bytes());
    frame.extend_from_slice(body);
    frame
}

fn parse_handshake(body: &[u8]) -> Result<TunnelParams> {
    let json: serde_json::Value = serde_json::from_slice(body)
        .map_err(|e| Error::msg(format!("the tunnel handshake is not JSON: {e}")))?;
    let text = |key: &str| -> Result<String> {
        json.get(key)
            .and_then(|v| v.as_str())
            .map(str::to_owned)
            .ok_or_else(|| Error::msg(format!("the tunnel handshake has no {key}")))
    };
    let params = |key: &str| {
        json.get("clientParameters")
            .and_then(|p| p.get(key))
            .and_then(serde_json::Value::as_u64)
    };
    Ok(TunnelParams {
        server_address: text("serverAddress")?,
        server_rsd_port: json
            .get("serverRSDPort")
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| u16::try_from(v).ok())
            .ok_or_else(|| Error::msg("the tunnel handshake has no serverRSDPort"))?,
        client_address: json
            .get("clientParameters")
            .and_then(|p| p.get("address"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| Error::msg("the tunnel handshake has no client address"))?,
        mtu: params("mtu")
            .and_then(|v| u16::try_from(v).ok())
            .ok_or_else(|| Error::msg("the tunnel handshake has no client mtu"))?,
    })
}

impl Syslog {
    pub fn start(client: &mut Lockdown) -> Result<Syslog> {
        Ok(Syslog {
            stream: client.start_service(SVC_SYSLOG, false)?,
        })
    }
}

impl Read for Syslog {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.stream.read(buf)
    }
}

impl Read for DebugServer {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.stream.read(buf)
    }
}

impl Write for DebugServer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.stream.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.stream.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cdtunnel_frame_carries_the_magic_then_the_body_length() {
        let frame = cdtunnel_frame(b"{}");
        assert_eq!(&frame[..8], b"CDTunnel");
        assert_eq!(&frame[8..10], &[0x00, 0x02]);
        assert_eq!(&frame[10..], b"{}");
    }

    #[test]
    fn the_handshake_names_the_two_ends_and_the_rsd_port() {
        // Measured on iPhone 13 / iOS 27.0.
        let body = br#"{"type":"serverHandshakeResponse","clientParameters":{"address":"fd39:71d6:3c89::2","netmask":"ffff:ffff:ffff:ffff::","mtu":16000},"serverAddress":"fd39:71d6:3c89::1","serverRSDPort":62022,"flags":1}"#;
        let params = parse_handshake(body).unwrap();
        assert_eq!(params.server_address, "fd39:71d6:3c89::1");
        assert_eq!(params.server_rsd_port, 62022);
        assert_eq!(params.client_address, "fd39:71d6:3c89::2");
        assert_eq!(params.mtu, 16000);
    }

    #[test]
    fn a_handshake_without_the_rsd_port_names_what_is_missing() {
        let error = parse_handshake(
            br#"{"serverAddress":"::1","clientParameters":{"address":"::2","mtu":1280}}"#,
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("serverRSDPort"),
            "the wall says: {error}"
        );
    }
}
