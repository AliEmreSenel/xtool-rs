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
        // The command as binary plist: the tunnel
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
                // EOF is a transport failure unless the device returned an
                // Error plist. Do not report it as a signature verdict.
                Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                    return Err(Error::Message(
                        "installation service disconnected before reporting completion".into(),
                    ));
                }
                Err(e) => return Err(e),
            };
            let dict = plistx::expect_dict(reply)?;
            if let Some(name) = dict.str("Error") {
                return Err(super::device_error(
                    name.to_owned(),
                    dict.str("ErrorDescription")
                        .unwrap_or("no description")
                        .to_owned(),
                ));
            }
            if dict.str("Status") == Some("Complete") {
                return Ok(());
            }
            status(&dict);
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
                // Developer installs must replace a running development app
                // immediately; ordinary app updates may only be staged.
                d.insert(
                    "ClientOptions".into(),
                    plistx::dict_with(|options| {
                        options.insert("PackageType".into(), "Developer".into());
                    }),
                );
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

    pub fn app_executable(&mut self, bundle_id: &str) -> Result<String> {
        let apps = self.lookup(Some(bundle_id))?;
        let app = apps
            .get(bundle_id)
            .and_then(Value::as_dictionary)
            .ok_or_else(|| Error::msg(format!("{bundle_id} is not installed")))?;
        let path = app
            .str("Path")
            .ok_or_else(|| Error::msg("installed app has no Path"))?;
        let executable = app
            .str("CFBundleExecutable")
            .ok_or_else(|| Error::msg("installed app has no CFBundleExecutable"))?;
        Ok(format!("{path}/{executable}"))
    }
}

/// Where an `.ipa` is staged on the device before installation. Xtool uses
/// `/PublicStaging` (AFC's root), which installation_proxy can read; the
/// staged file keeps its `.ipa` suffix (`/PublicStaging/<uuid>.ipa`).
pub const STAGING_DIR: &str = "/PublicStaging";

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
        if reply.get("ImagePresent").and_then(Value::as_boolean) == Some(false) {
            return Ok(None);
        }
        Ok(reply
            .data("ImageSignature")
            .or_else(|| reply.array("ImageSignature")?.first()?.as_data())
            .filter(|data| !data.is_empty())
            .map(<[u8]>::to_vec))
    }

    /// Mounted images, including personalized developer images on iOS 17+.
    /// On recent releases LookupImage may omit their signatures entirely.
    pub fn mounted_images(&mut self) -> Result<Vec<Dictionary>> {
        let reply = self.command(&plistx::dict_of(|d| {
            d.insert("Command".into(), Value::from("CopyDevices"));
        }))?;
        let entries = reply
            .array("EntryList")
            .ok_or_else(|| Error::msg("image mounter did not return EntryList"))?;
        Ok(entries
            .iter()
            .filter_map(Value::as_dictionary)
            .cloned()
            .collect())
    }

    pub fn personalization_identifiers(&mut self) -> Result<Dictionary> {
        let reply = self.command(&plistx::dict_of(|d| {
            d.insert(
                "Command".into(),
                Value::from("QueryPersonalizationIdentifiers"),
            );
        }))?;
        reply
            .dict("PersonalizationIdentifiers")
            .cloned()
            .ok_or_else(|| Error::msg("image mounter returned no personalization identifiers"))
    }

    pub fn personalization_nonce(&mut self) -> Result<Vec<u8>> {
        let reply = self.command(&plistx::dict_of(|d| {
            d.insert("Command".into(), Value::from("QueryNonce"));
            d.insert(
                "PersonalizedImageType".into(),
                Value::from("DeveloperDiskImage"),
            );
        }))?;
        reply
            .data("PersonalizationNonce")
            .map(<[u8]>::to_vec)
            .ok_or_else(|| Error::msg("image mounter returned no personalization nonce"))
    }

    pub fn mount_personalized(
        &mut self,
        image: &[u8],
        trust_cache: &[u8],
        ticket: &[u8],
    ) -> Result<()> {
        self.upload("Personalized", ticket, image)?;
        let reply = self.command(&plistx::dict_of(|d| {
            d.insert("Command".into(), Value::from("MountImage"));
            d.insert("ImageType".into(), Value::from("Personalized"));
            d.insert("ImageSignature".into(), Value::Data(ticket.to_vec()));
            d.insert("ImageTrustCache".into(), Value::Data(trust_cache.to_vec()));
        }))?;
        if reply.str("Status") != Some("Complete") {
            return Err(Error::msg(format!(
                "personalized image mount failed: {}",
                plistx::summarize(&Value::Dictionary(reply))
            )));
        }
        Ok(())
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
/// The lockdown service speaks RSP on the TLS stream; the tunnel's
/// debugproxy speaks it on a bare socket, so the protocol rides any
/// `Read + Write` and only the service doors are stream-bound.
pub struct DebugServer<S = Stream> {
    stream: S,
    ack: bool,
}

/// The general registers after a stop, in GDB's arm64 order: x0..x30,
/// sp, pc (cpsr follows the pc and is not kept).
pub struct Registers {
    pub x: [u64; 31],
    pub sp: u64,
    pub pc: u64,
}

impl DebugServer {
    /// Prefer the TLS-wrapped DVT proxy, fall back to the plain service.
    pub fn start(client: &mut Lockdown) -> Result<DebugServer> {
        let stream = client.start_debugserver()?;
        Ok(DebugServer::new(stream))
    }

    /// Launch `bundle_id`'s executable: look it up, then run it under
    /// debugserver and detach.
    pub fn launch_app(client: &mut Lockdown, bundle_id: &str, args: &[String]) -> Result<()> {
        let mut inst = InstallationProxy::start(client)?;
        let executable = inst.app_executable(bundle_id)?;
        let mut argv = vec![executable];
        argv.extend(args.iter().cloned());
        let mut server = DebugServer::start(client)?;
        server.launch(&argv)
    }
}

impl<S: Read + Write> DebugServer<S> {
    /// One debugserver session on a raw RSP socket — the tunnel's
    /// debugproxy is debugserver, packets bare on the stream.
    pub fn new(stream: S) -> DebugServer<S> {
        DebugServer { stream, ack: true }
    }

    pub fn into_inner(self) -> S {
        self.stream
    }

    /// Send `$packet#checksum`, read the reply, acknowledge it.
    pub fn command(&mut self, packet: &str) -> Result<String> {
        let checksum: u8 = packet.bytes().fold(0u8, |acc, b| acc.wrapping_add(b));
        let out = format!("${packet}#{checksum:02X}");
        // debugserver wants the packet framed with `$…#`, no trailing newline.
        self.stream.write_all(out.as_bytes())?;
        self.stream.flush()?;
        loop {
            let reply = self.receive_packet()?;
            if let Some(console) = reply.strip_prefix('O').and_then(|v| hex::decode(v).ok()) {
                std::io::stderr().write_all(&console)?;
            } else {
                return Ok(reply);
            }
        }
    }

    /// Read one `$…#xx` packet — including the ones debugserver sends
    /// unasked: the stop reply that follows an attach's `OK`.
    pub fn receive_packet(&mut self) -> Result<String> {
        const MAX_PACKET: usize = 4 * 1024 * 1024;
        for _ in 0..3 {
            let mut byte = [0u8; 1];
            loop {
                self.stream.read_exact(&mut byte)?;
                match byte[0] {
                    b'$' => break,
                    b'+' if self.ack => continue,
                    b'-' => return Err(Error::msg("debugserver rejected the packet checksum")),
                    other => return Err(Error::msg(format!("unexpected RSP byte {other:#04x}"))),
                }
            }
            let mut wire = Vec::new();
            loop {
                self.stream.read_exact(&mut byte)?;
                if byte[0] == b'#' {
                    break;
                }
                if wire.len() >= MAX_PACKET {
                    return Err(Error::msg("debugserver packet exceeds 4 MiB"));
                }
                wire.push(byte[0]);
            }
            let mut checksum = [0u8; 2];
            self.stream.read_exact(&mut checksum)?;
            let expected = std::str::from_utf8(&checksum)
                .ok()
                .and_then(|s| u8::from_str_radix(s, 16).ok());
            let actual = wire.iter().fold(0u8, |sum, b| sum.wrapping_add(*b));
            // Apple's debugproxy uses #00 once no-ack mode is negotiated.
            if self.ack && expected != Some(actual) {
                self.stream.write_all(b"-")?;
                self.stream.flush()?;
                continue;
            }
            if self.ack {
                self.stream.write_all(b"+")?;
                self.stream.flush()?;
            }
            let mut body = Vec::new();
            let mut at = 0;
            while at < wire.len() {
                match wire[at] {
                    b'}' => {
                        at += 1;
                        body.push(
                            *wire
                                .get(at)
                                .ok_or_else(|| Error::msg("truncated RSP escape"))?
                                ^ 0x20,
                        );
                    }
                    b'*' => {
                        at += 1;
                        let count = wire
                            .get(at)
                            .and_then(|b| b.checked_sub(29))
                            .ok_or_else(|| Error::msg("invalid RSP repeat"))?;
                        let value = *body
                            .last()
                            .ok_or_else(|| Error::msg("RSP repeat without a preceding byte"))?;
                        if body.len() + usize::from(count) > MAX_PACKET {
                            return Err(Error::msg("expanded RSP packet exceeds 4 MiB"));
                        }
                        body.extend(std::iter::repeat_n(value, usize::from(count)));
                    }
                    value => body.push(value),
                }
                at += 1;
            }
            return String::from_utf8(body).map_err(|_| Error::msg("RSP response is not UTF-8"));
        }
        Err(Error::msg(
            "debugserver repeatedly sent an invalid checksum",
        ))
    }

    /// Negotiate packet features, no-ack mode and readable device errors.
    pub fn set_max_packet_size(&mut self) -> Result<()> {
        self.initialize(true)
    }

    /// Keep acknowledgement mode intact while preparing an attach for LLDB;
    /// LLDB must negotiate no-ack mode on the same connection itself.
    pub fn prepare_forwarding(&mut self) -> Result<()> {
        self.initialize(false)
    }

    fn initialize(&mut self, no_ack: bool) -> Result<()> {
        self.stream.write_all(b"+")?;
        self.command("qSupported:PacketSize=4000")?;
        if no_ack && self.command("QStartNoAckMode")? == "OK" {
            self.ack = false;
        }
        self.command("QEnableErrorStrings")?;
        self.command("QSetDetachOnError:1")?;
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
            if idx > 0 {
                packet.push(',');
            }
            // Apple's A packet uses decimal lengths and argument indices.
            packet.push_str(&format!("{},{idx},", hex.len()));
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
        self.launch_stopped(argv)?;
        self.detach()
    }

    pub fn launch_stopped(&mut self, argv: &[String]) -> Result<u32> {
        self.command("QSetDetachOnError:1")?;
        if let Some(directory) = argv
            .first()
            .and_then(|p| std::path::Path::new(p).parent())
            .and_then(|p| p.to_str())
        {
            self.command(&format!("QSetWorkingDir:{}", hex::encode(directory)))?;
        }
        self.set_argv(argv)?;
        let reply = self.command("qLaunchSuccess")?;
        if reply != "OK" {
            return Err(Error::msg(format!(
                "the app did not launch (debugserver said {reply})"
            )));
        }
        self.current_pid()
    }

    /// Attach to a process by name and immediately detach, which is what
    /// Xtool's Debugger does to wake a suspended launch.
    pub fn attach(&mut self, process: &str) -> Result<()> {
        loop {
            let reply = self.command(&format!("vAttachWait;{}", hex::encode(process)))?;
            if !reply.is_empty() {
                break;
            }
        }
        self.detach()
    }

    /// Attach to a running process by pid: debugserver accepts (`OK`)
    /// and stops it with a `T` signal packet; from that stop the
    /// registers read. (Some debugserver builds answer the attach with
    /// the stop packet directly — both orders end the same way.)
    pub fn attach_pid(&mut self, pid: u32) -> Result<String> {
        let reply = self.command(&format!("vAttach;{pid:x}"))?;
        if reply.starts_with('E') {
            return Err(Error::msg(format!(
                "debugserver refused pid {pid}: {reply}"
            )));
        }
        if reply.starts_with(['T', 'S']) {
            return Ok(reply);
        }
        if reply != "OK" {
            return Err(Error::msg(format!("unexpected attach response: {reply}")));
        }
        let stop = self.receive_packet()?;
        if !stop.starts_with(['T', 'S']) {
            return Err(Error::msg(format!("process did not stop: {stop}")));
        }
        Ok(stop)
    }

    pub fn detach(&mut self) -> Result<()> {
        let reply = self.command("D")?;
        if reply != "OK" {
            return Err(Error::msg(format!("debugserver detach failed: {reply}")));
        }
        Ok(())
    }

    pub fn current_pid(&mut self) -> Result<u32> {
        let reply = self.command("qProcessInfo")?;
        let pid = reply
            .split(';')
            .find_map(|field| field.strip_prefix("pid:"))
            .unwrap_or("");
        u32::from_str_radix(pid, 16)
            .map_err(|_| Error::msg(format!("debugserver returned no process id: {reply}")))
    }

    /// ARM64 GPRs after a stop: 31 x registers, sp and pc, each 8 bytes.
    pub fn registers(&mut self) -> Result<Registers> {
        // An armv7 device, iOS 10 at the latest, keeps 32-bit registers.
        // debugserver names its CPU in qHostInfo: `cputype:12` is ARM.
        let host = self.command("qHostInfo").unwrap_or_default();
        if host.split(';').any(|field| field == "cputype:12") {
            let bulk = self.command("g")?;
            if !bulk.is_empty() {
                return parse_arm32_registers(&bulk);
            }
            let mut reply = String::new();
            for register in 0..16 {
                let value = self.command(&format!("p{register:x}"))?;
                if value.len() != 8 {
                    return Err(Error::msg(format!(
                        "debugserver refused ARM register {register}: {value}"
                    )));
                }
                reply.push_str(&value);
            }
            return parse_arm32_registers(&reply);
        }
        let bulk = self.command("g")?;
        if !bulk.is_empty() {
            return parse_registers(&bulk);
        }
        // Current debugproxy builds omit the bulk g packet, but implement p.
        let mut reply = String::new();
        for register in 0..33 {
            let value = self.command(&format!("p{register:x}"))?;
            if value.len() != 16 {
                return Err(Error::msg(format!(
                    "debugserver refused ARM64 register {register}: {value}"
                )));
            }
            reply.push_str(&value);
        }
        parse_registers(&reply)
    }
}

/// ARM's r0-r15 are 32-bit little-endian values, cpsr and the VFP registers
/// after them. They go where an ARM64 reader looks: r0-r12 in `x`, the link
/// register r14 in `x[30]`, sp (r13) and pc (r15) in their own fields.
fn parse_arm32_registers(reply: &str) -> Result<Registers> {
    let bytes = hex::decode(reply)
        .map_err(|_| Error::msg("debugserver returned a non-hex register file"))?;
    if bytes.len() < 16 * 4 {
        return Err(Error::msg(
            "debugserver returned a truncated ARM register file",
        ));
    }
    let r = |i: usize| u32::from_le_bytes(bytes[i * 4..i * 4 + 4].try_into().unwrap()) as u64;
    let mut x = [0u64; 31];
    for (i, slot) in x.iter_mut().enumerate().take(13) {
        *slot = r(i);
    }
    x[30] = r(14);
    Ok(Registers {
        x,
        sp: r(13),
        pc: r(15),
    })
}

/// ARM64 GPRs are 64-bit little-endian values; SIMD registers follow them.
fn parse_registers(reply: &str) -> Result<Registers> {
    let bytes = hex::decode(reply)
        .map_err(|_| Error::msg("debugserver returned a non-hex register file"))?;
    if bytes.len() < 33 * 8 {
        return Err(Error::msg(
            "debugserver returned a truncated ARM64 register file",
        ));
    }
    let mut words = [0u64; 33];
    for (i, word) in words.iter_mut().enumerate() {
        *word = u64::from_le_bytes(bytes[i * 8..i * 8 + 8].try_into().unwrap());
    }
    Ok(Registers {
        x: words[..31].try_into().unwrap(),
        sp: words[31],
        pc: words[32],
    })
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

impl<S: Read> Read for DebugServer<S> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.stream.read(buf)
    }
}

impl<S: Write> Write for DebugServer<S> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.stream.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.stream.flush()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_arm_register_file_reads_as_32_bit_words() {
        let words: Vec<u32> = (0..17).map(|i| 0x1000 + i).collect();
        let hex: String = words
            .iter()
            .flat_map(|w| w.to_le_bytes())
            .map(|b| format!("{b:02x}"))
            .collect();
        let regs = super::parse_arm32_registers(&hex).unwrap();
        assert_eq!(regs.x[0], 0x1000);
        assert_eq!(regs.x[12], 0x100c);
        assert_eq!(regs.sp, 0x100d, "r13");
        assert_eq!(regs.x[30], 0x100e, "lr, r14");
        assert_eq!(regs.pc, 0x100f, "r15");
    }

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

    #[test]
    fn the_register_file_is_x_sp_pc_little_endian() {
        // ARM64 GPRs are 8 bytes, followed by a 4-byte CPSR and SIMD state.
        let mut reply = String::new();
        for word in 0..33u64 {
            let value = 0x1000 + word;
            for byte in value.to_le_bytes() {
                reply.push_str(&format!("{byte:02x}"));
            }
        }
        reply.push_str("00000000");
        let regs = parse_registers(&reply).unwrap();
        assert_eq!(regs.x[0], 0x1000);
        assert_eq!(regs.x[30], 0x1000 + 30); // lr
        assert_eq!(regs.sp, 0x1000 + 31);
        assert_eq!(regs.pc, 0x1000 + 32);
        // An answer shorter than the register file is the wall, not zeros.
        assert!(parse_registers(&reply[..100]).is_err());
    }

    struct Wire {
        input: std::io::Cursor<Vec<u8>>,
        output: Vec<u8>,
    }
    impl Read for Wire {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.input.read(buf)
        }
    }
    impl Write for Wire {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.output.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    fn server(reply: &[u8]) -> DebugServer<Wire> {
        DebugServer::new(Wire {
            input: std::io::Cursor::new(reply.to_vec()),
            output: Vec::new(),
        })
    }

    #[test]
    fn installation_errors_take_precedence_over_progress_or_complete_status() {
        for status in ["", "Installing", "Complete"] {
            let mut response = Vec::new();
            Value::Dictionary(plistx::dict_of(|d| {
                d.insert("Status".into(), status.into());
                d.insert("Error".into(), "ApplicationVerificationFailed".into());
                d.insert(
                    "ErrorDescription".into(),
                    "device rejected the bundle".into(),
                );
            }))
            .to_writer_binary(&mut response)
            .unwrap();
            let mut input = (response.len() as u32).to_be_bytes().to_vec();
            input.extend_from_slice(&response);
            let mut proxy = InstallationProxy::over(Wire {
                input: std::io::Cursor::new(input),
                output: Vec::new(),
            });
            let error = proxy
                .install("/PublicStaging/test.ipa", |_| {
                    panic!("error is not progress")
                })
                .unwrap_err();
            assert!(error.to_string().contains("ApplicationVerificationFailed"));
            assert!(error.to_string().contains("device rejected the bundle"));
            let request =
                Value::from_reader(std::io::Cursor::new(&proxy.stream.output[4..])).unwrap();
            assert_eq!(
                request
                    .as_dictionary()
                    .unwrap()
                    .get("ClientOptions")
                    .unwrap()
                    .as_dictionary()
                    .unwrap()
                    .get("PackageType")
                    .unwrap()
                    .as_string(),
                Some("Developer")
            );
        }
    }

    #[test]
    fn rsp_accepts_packets_with_or_without_a_separate_ack() {
        for wire in [b"+$OK#9a".as_slice(), b"$OK#9a"] {
            let mut server = server(wire);
            assert_eq!(server.receive_packet().unwrap(), "OK");
            assert_eq!(server.stream.output, b"+");
        }
    }

    #[test]
    fn rsp_rejects_a_bad_checksum_and_accepts_the_retransmission() {
        let mut server = server(b"$OK#00$OK#9a");
        assert_eq!(server.receive_packet().unwrap(), "OK");
        assert_eq!(server.stream.output, b"-+");
    }

    #[test]
    fn apple_no_ack_mode_uses_placeholder_checksums() {
        let mut server = server(b"$OK#00$QC0#00");
        server.ack = false;
        assert_eq!(server.receive_packet().unwrap(), "OK");
        assert_eq!(server.receive_packet().unwrap(), "QC0");
        assert!(server.stream.output.is_empty());
    }

    #[test]
    fn rsp_decodes_escaped_bytes_and_run_length_encoding() {
        let mut server = server(b"$a}\x03#e1$0* #7a");
        assert_eq!(server.receive_packet().unwrap(), "a#");
        assert_eq!(server.receive_packet().unwrap(), "0000");
    }

    #[test]
    fn apple_launch_arguments_have_decimal_lengths_and_no_leading_comma() {
        let mut server = server(b"+$OK#9a");
        server.set_argv(&["abcdef".into(), "x".into()]).unwrap();
        assert!(server
            .stream
            .output
            .starts_with(b"$A12,0,616263646566,2,1,78#"));
    }
}
