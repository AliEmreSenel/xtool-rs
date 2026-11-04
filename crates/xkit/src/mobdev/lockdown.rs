//! The lockdownd daemon: device info, pairing, sessions and service launches.
//!
//! Lockdownd answers plain plists until `StartSession` says
//! `EnableSessionSSL`, after which every message on that stream — and on every
//! service stream started with a session key — travels through TLS built from
//! the pairing's root certificate.
//!
//! The pairing record is Xtool's own: generated from the device's public key
//! and kept at `<lockdown dir>/<UDID>.plist`, which is where usbmuxd and
//! the reference library keep theirs, so records are interchangeable.

use plist::Value;

use crate::plistx::{self, DictExt};
use crate::{Error, Result};

use super::pairing::{self, PairRecord};
use super::{usbmux, Stream, LABEL, LOCKDOWN_PORT};

/// An open connection to a device's lockdownd.
pub struct Lockdown {
    stream: Stream,
    device: u32,
    udid: String,
    record: Option<PairRecord>,
    session: Option<String>,
    product_version: String,
    device_name: String,
    product_type: String,
    device_class: String,
}

impl Lockdown {
    /// Connect to the lockdownd of one device, without handshaking.
    pub fn open(device: u32) -> Result<Self> {
        Ok(Self {
            stream: Stream::plain(usbmux::tunnel(device, LOCKDOWN_PORT)?)?,
            device,
            udid: String::new(),
            record: None,
            session: None,
            product_version: String::new(),
            device_name: String::new(),
            product_type: String::new(),
            device_class: String::new(),
        })
    }

    /// Connect to the device `udid` selects, or to the only device attached,
    /// and run the full handshake: info, pairing, session, TLS.
    ///
    /// On a first pairing the device asks the user to tap "Trust"; this fails
    /// with a message saying so.
    pub fn connect(udid: Option<&str>) -> Result<Self> {
        let device = usbmux::pick(udid)?;
        let mut me = Self::open(device.device_id)?;
        me.udid = device.udid;
        me.handshake()?;
        Ok(me)
    }

    /// The usbmuxd handle of the device behind this connection.
    pub fn device_id(&self) -> u32 {
        self.device
    }

    /// The device UDID.
    pub fn udid(&self) -> &str {
        &self.udid
    }

    /// The system version, e.g. `18.5`.
    pub fn product_version(&self) -> &str {
        &self.product_version
    }

    /// The system version as `(major, minor)`.
    pub fn os_version(&self) -> (u32, u32) {
        let mut parts = self.product_version.split('.');
        let number = |part: Option<&str>| part.and_then(|p| p.parse().ok()).unwrap_or(0);
        (number(parts.next()), number(parts.next()))
    }

    /// The name the user gave the device.
    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    /// The model identifier, e.g. `iPhone16,2`.
    pub fn product_type(&self) -> &str {
        &self.product_type
    }

    /// `iPhone`, `iPad`, `AppleTV`, …
    pub fn device_class(&self) -> &str {
        &self.device_class
    }

    /// The pairing record in use.
    pub fn record(&self) -> Result<&PairRecord> {
        self.record
            .as_ref()
            .ok_or_else(|| Error::msg("this connection has no pairing record"))
    }

    /// Read one value from the device, optionally within a preference domain.
    pub fn value(&mut self, domain: Option<&str>, key: &str) -> Result<Value> {
        let request = plistx::dict_with(|d| {
            d.insert("Label".into(), Value::from(LABEL));
            d.insert("Request".into(), Value::from("GetValue"));
            d.insert("Key".into(), Value::from(key));
            if let Some(domain) = domain {
                d.insert("Domain".into(), Value::from(domain));
            }
        });
        self.send(&request)?;
        let reply = self.recv()?;
        plistx::expect_dict(reply)?
            .get("Value")
            .cloned()
            .ok_or_else(|| Error::Device {
                name: "NoValue".into(),
                description: format!("lockdownd has no value for '{key}'"),
            })
    }

    /// Read one string value, falling back to `default`.
    pub fn string_or(&mut self, key: &str, default: &str) -> String {
        match self.value(None, key) {
            Ok(Value::String(text)) => text,
            _ => default.to_owned(),
        }
    }

    /// Start a service and return its stream, TLS-wrapped when the device asks
    /// for it.
    ///
    /// Each service gets its own tunnel: after a usbmuxd `Connect` the control
    /// socket becomes that one TCP stream, so streams cannot be shared.
    pub fn start_service(&mut self, name: &str, escrow: bool) -> Result<Stream> {
        let mut request = plistx::dict_of(|d| {
            d.insert("Label".into(), Value::from(LABEL));
            d.insert("Request".into(), Value::from("StartService"));
            d.insert("Service".into(), Value::from(name));
        });
        if let Some(session) = &self.session {
            request.insert("SessionID".into(), Value::from(session.clone()));
        }
        if escrow {
            let bag = self
                .record()?
                .escrow_bag()
                .ok_or_else(|| Error::msg("the pairing has no EscrowBag; pair again"))?
                .to_vec();
            request.insert("EscrowBag".into(), Value::Data(bag));
        }
        self.send(&Value::Dictionary(request))?;
        let reply = self.recv()?;
        let reply = self.stream.check_result(reply)?;
        let port = reply.int("Port").ok_or_else(|| Error::Device {
            name: "NoPort".into(),
            description: format!("{name} reported no port"),
        })?;
        let socket = usbmux::tunnel(self.device, u16::try_from(port).unwrap_or(0))?;
        let stream = Stream::plain(socket)?;
        if reply.boolean("EnableServiceSSL").unwrap_or(false) {
            self.upgrade_tls(stream)
        } else {
            Ok(stream)
        }
    }

    /// Open the debugserver that launches and controls apps.
    pub fn start_debugserver(&mut self) -> Result<Stream> {
        // The DVT proxy is the modern endpoint; older firmwares answer on the
        // plain debugserver.
        match self.start_service(super::SVC_DEBUGSERVER_SECURE, true) {
            Ok(stream) => Ok(stream),
            Err(first) => self
                .start_service(super::SVC_DEBUGSERVER, true)
                .map_err(|second| {
                    Error::msg(format!(
                        "no debugserver: {first}; retried the plain service: {second} — iOS 17+ \
                         serves debugserver only over the RemoteXPC tunnel, which xtool does \
                         not speak; the device log (`xtool logs`) still shows crashes"
                    ))
                }),
        }
    }

    /// Say goodbye; the device drops the session immediately.
    pub fn goodbye(&mut self) -> Result<()> {
        let request = plistx::dict_with(|d| {
            d.insert("Label".into(), Value::from(LABEL));
            d.insert("Request".into(), Value::from("Goodbye"));
        });
        self.send(&request)
    }

    /// Device identity, pairing and a session, in the order the protocol needs.
    fn handshake(&mut self) -> Result<()> {
        self.product_version = self.string_or("ProductVersion", "0.0");
        self.device_name = self.string_or("DeviceName", "iOS Device");
        self.product_type = self.string_or("ProductType", "");
        self.device_class = self.string_or("DeviceClass", "iPhone");
        if self.udid.is_empty() {
            self.udid = usbmux::devices()?
                .into_iter()
                .find(|d| d.device_id == self.device)
                .map(|d| d.udid)
                .filter(|u| !u.is_empty())
                .ok_or_else(|| Error::msg("usbmuxd reported no serial for this device"))?;
        }

        // iOS 27 kills the connection on `ValidatePair` (measured: the socket
        // dies on the request, public-view and full-record forms alike).
        // The reference library validates by *sending* the record: StartSession is
        // the check. A record the device does not know answers with an error,
        // and pairing runs from scratch.
        match PairRecord::load(&self.udid)? {
            Some(record) => {
                self.record = Some(record);
                if let Err(first) = self.start_session() {
                    tracing::debug!("device rejected the pairing record: {first}; pairing again");
                    self.record = None;
                    self.pair()?;
                    self.start_session()?;
                }
            }
            None => {
                self.pair()?;
                self.start_session()?;
            }
        }
        Ok(())
    }

    /// Pair the device and write the record to disk.
    ///
    /// The device must be unlocked, and on a first pairing the user must tap
    /// "Trust" — this returns a message saying so when it is refused.
    pub fn pair(&mut self) -> Result<PairRecord> {
        let public_key = match self.value(None, "DevicePublicKey")? {
            Value::Data(key) => key,
            _ => {
                return Err(Error::msg(
                    "the device sent no public key: unlock it and trust this computer",
                ))
            }
        };
        self.pair_with_record(PairRecord::generate(&public_key)?)
    }

    /// Send a generated record, keep the device's answer, and save it.
    fn pair_with_record(&mut self, mut record: PairRecord) -> Result<PairRecord> {
        let request = plistx::dict_with(|d| {
            d.insert("Label".into(), Value::from(LABEL));
            d.insert("Request".into(), Value::from("Pair"));
            d.insert("PairRecord".into(), Value::Dictionary(record.public_view()));
            d.insert("ProtocolVersion".into(), Value::from(2i64));
            d.insert(
                "PairingOptions".into(),
                plistx::dict_with(|o| {
                    o.insert("ExtendedPairingErrors".into(), Value::Boolean(true));
                }),
            );
        });
        self.send(&request)?;
        let reply = self.recv()?;
        let reply = self
            .stream
            .check_result(reply)
            .map_err(|e| trust_error(&e))?;
        record.with_pair_response(&reply);
        if let Ok(Value::String(address)) = self.value(None, "WiFiMACAddress") {
            record.with_wifi_address(&address);
        }
        record.save(&self.udid)?;
        tracing::info!("paired with {}", self.device_name);
        Ok(record)
    }

    /// Forget this computer's pairing record for the device.
    pub fn unpair(&mut self) -> Result<()> {
        pairing::delete(&self.udid)
    }

    /// Open a session, which is what makes service launches work.
    fn start_session(&mut self) -> Result<()> {
        let record = self.record()?;
        let host_id = record.host_id()?.to_owned();
        let buid = record.system_buid()?.to_owned();
        let request = plistx::dict_with(|d| {
            d.insert("Label".into(), Value::from(LABEL));
            d.insert("Request".into(), Value::from("StartSession"));
            d.insert("HostID".into(), Value::from(host_id));
            d.insert("SystemBUID".into(), Value::from(buid));
        });
        self.send(&request)?;
        let reply = self.recv()?;
        let reply = self
            .stream
            .check_result(reply)
            .map_err(|e| trust_error(&e))?;
        let session = reply
            .str("SessionID")
            .ok_or_else(|| Error::msg("lockdownd sent no SessionID"))?
            .to_owned();
        let ssl = reply.boolean("EnableSessionSSL").unwrap_or(false);
        self.session = Some(session);
        if ssl {
            let stream = std::mem::replace(&mut self.stream, Stream::Closed);
            self.stream = self.upgrade_tls(stream)?;
        }
        Ok(())
    }

    /// Wrap `stream` in the client TLS the pairing implies.
    fn upgrade_tls(&self, stream: Stream) -> Result<Stream> {
        let record = self.record()?;
        Stream::tls(
            stream.into_plain()?,
            record.root_cert_pem()?,
            record.host_cert_pem()?,
            record.root_key_pem()?,
        )
    }

    fn send(&mut self, value: &Value) -> Result<()> {
        self.stream.send_plist(value)
    }

    fn recv(&mut self) -> Result<Value> {
        self.stream.recv_plist()
    }
}

/// Turn a pairing refusal into something the user can act on.
fn trust_error(error: &Error) -> Error {
    let text = error.to_string();
    if text.contains("Password") || text.contains("PairingDialogResponsePending") {
        Error::msg("unlock the iPhone and tap Trust on this computer, then run this again")
    } else {
        Error::msg(format!("pairing failed: {text}"))
    }
}
