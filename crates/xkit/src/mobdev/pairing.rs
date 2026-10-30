//! Pairing: the host identity, and the record that proves it to a device.
//!
//! A pairing record is an XML plist at `<lockdown dir>/<UDID>.plist` — the
//! same file usbmuxd reads, so records written here are usable by the rest of
//! the toolchain. It holds the device, host and root certificates (PEM), the
//! root private key (PEM), a `HostID` uuid, the host `SystemBUID`, and the
//! device's `EscrowBag`.
//!
//! Certificates are generated exactly the way the reference library does: RSA-2048
//! for the root and host keys, a self-signed root CA, a host certificate
//! signed by the root, and a device certificate built from the device's
//! public key and signed by the root. Serial numbers are 0, validity is ten
//! years, signatures are SHA-256.

use std::path::PathBuf;

use openssl::asn1::{Asn1Integer, Asn1Time};
use openssl::bn::BigNum;
use openssl::hash::MessageDigest;
use openssl::nid::Nid;
use openssl::pkey::{PKey, Private};
use openssl::rsa::Rsa;
use openssl::x509::extension::{BasicConstraints, KeyUsage};
use openssl::x509::{X509Builder, X509Name, X509NameBuilder, X509};
use plist::{Dictionary, Value};

use crate::paths;
use crate::plistx::{self, DictExt};
use crate::{Error, Result};

/// Ten years, like the reference library.
const VALID_DAYS: u32 = 3650;

pub const KEY_DEVICE_CERT: &str = "DeviceCertificate";
pub const KEY_HOST_CERT: &str = "HostCertificate";
pub const KEY_ROOT_CERT: &str = "RootCertificate";
pub const KEY_ROOT_KEY: &str = "RootPrivateKey";
pub const KEY_HOST_KEY: &str = "HostPrivateKey";
pub const KEY_HOST_ID: &str = "HostID";
pub const KEY_SYSTEM_BUID: &str = "SystemBUID";
pub const KEY_ESCROW_BAG: &str = "EscrowBag";
pub const KEY_WIFI_MAC: &str = "WiFiMACAddress";

pub fn record_path(udid: &str) -> PathBuf {
    paths::lockdown_dir().join(format!("{udid}.plist"))
}

pub fn exists(udid: &str) -> bool {
    record_path(udid).is_file()
}

pub fn delete(udid: &str) -> Result<()> {
    let path = record_path(udid);
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// The host's stable BUID: a uuid that identifies *this computer* to devices.
/// Kept so every device sees the same host.
pub fn system_buid() -> Result<String> {
    let path = paths::lockdown_dir().join("SystemBUID");
    if let Ok(text) = std::fs::read_to_string(&path) {
        let trimmed = text.trim().to_owned();
        if !trimmed.is_empty() {
            return Ok(trimmed);
        }
    }
    let buid = uuid::Uuid::new_v4().to_string().to_uppercase();
    // usbmuxd's own directory may not be writable when unprivileged; failing
    // to persist it only means the next run picks a new BUID.
    let _ = paths::write_atomic(&path, buid.as_bytes());
    Ok(buid)
}

fn subject_name(common: &str) -> Result<X509Name> {
    let mut builder = X509NameBuilder::new()?;
    builder.append_entry_by_nid(Nid::COMMONNAME, common)?;
    Ok(builder.build())
}

fn rsa_key() -> Result<PKey<Private>> {
    Ok(PKey::from_rsa(Rsa::generate(2048)?)?)
}

fn serial_zero() -> Result<Asn1Integer> {
    let zero = BigNum::from_u32(0)?;
    Ok(Asn1Integer::from_bn(&zero)?)
}

fn make_cert(key: &PKey<Private>, issuer: &PKey<Private>, common: &str, ca: bool) -> Result<X509> {
    let mut builder = X509Builder::new()?;
    let name = subject_name(common)?;
    let serial = serial_zero()?;
    let not_before = Asn1Time::days_from_now(0)?;
    let not_after = Asn1Time::days_from_now(VALID_DAYS)?;
    builder.set_version(2)?;
    builder.set_serial_number(&serial)?;
    builder.set_subject_name(&name)?;
    builder.set_issuer_name(&name)?;
    builder.set_pubkey(key)?;
    builder.set_not_before(&not_before)?;
    builder.set_not_after(&not_after)?;
    if ca {
        builder.append_extension(BasicConstraints::new().critical().ca().build()?)?;
    } else {
        builder.append_extension(BasicConstraints::new().critical().build()?)?;
        builder.append_extension(
            KeyUsage::new()
                .critical()
                .digital_signature()
                .key_encipherment()
                .build()?,
        )?;
    }
    builder.sign(issuer, MessageDigest::sha256())?;
    Ok(builder.build())
}

/// Build the device certificate from the DER `SubjectPublicKeyInfo` the device
/// reports as `DevicePublicKey`.
fn device_cert(device_public_key_der: &[u8], root_key: &PKey<Private>) -> Result<X509> {
    let pubkey = PKey::public_key_from_der(device_public_key_der)
        .map_err(|e| Error::msg(format!("device sent an unusable public key: {e}")))?;
    let mut builder = X509Builder::new()?;
    let subject = subject_name("Device")?;
    let issuer = subject_name("xtool")?;
    let serial = serial_zero()?;
    let not_before = Asn1Time::days_from_now(0)?;
    let not_after = Asn1Time::days_from_now(VALID_DAYS)?;
    builder.set_version(2)?;
    builder.set_serial_number(&serial)?;
    builder.set_subject_name(&subject)?;
    builder.set_issuer_name(&issuer)?;
    builder.set_pubkey(&pubkey)?;
    builder.set_not_before(&not_before)?;
    builder.set_not_after(&not_after)?;
    builder.append_extension(BasicConstraints::new().critical().build()?)?;
    builder.append_extension(
        KeyUsage::new()
            .critical()
            .digital_signature()
            .key_encipherment()
            .build()?,
    )?;
    builder.sign(root_key, MessageDigest::sha256())?;
    Ok(builder.build())
}

/// A pairing record, as stored on disk.
pub struct PairRecord {
    dict: Dictionary,
}

impl PairRecord {
    pub fn load(udid: &str) -> Result<Option<PairRecord>> {
        let path = record_path(udid);
        if !path.is_file() {
            return Ok(None);
        }
        let bytes = std::fs::read(&path)
            .map_err(|e| Error::msg(format!("cannot read {}: {e}", path.display())))?;
        let value = plistx::decode(&bytes)
            .map_err(|e| Error::msg(format!("cannot parse {}: {e}", path.display())))?;
        let dict = plistx::expect_dict(value)?;
        Ok(Some(PairRecord { dict }))
    }

    pub fn save(&self, udid: &str) -> Result<()> {
        let path = record_path(udid);
        let bytes = plistx::encode_xml(&Value::Dictionary(self.dict.clone()))?;
        paths::write_atomic_private(&path, &bytes)
    }

    fn data(&self, key: &str) -> Result<&[u8]> {
        self.dict.data(key).ok_or_else(|| {
            Error::msg(format!(
                "pair record is missing the {key} entry; unpair and pair again"
            ))
        })
    }

    fn string(&self, key: &str) -> Result<&str> {
        self.dict.str(key).ok_or_else(|| {
            Error::msg(format!(
                "pair record is missing the {key} entry; unpair and pair again"
            ))
        })
    }

    pub fn root_cert_pem(&self) -> Result<&[u8]> {
        self.data(KEY_ROOT_CERT)
    }
    pub fn host_cert_pem(&self) -> Result<&[u8]> {
        self.data(KEY_HOST_CERT)
    }
    pub fn device_cert_pem(&self) -> Result<&[u8]> {
        self.data(KEY_DEVICE_CERT)
    }
    pub fn root_key_pem(&self) -> Result<&[u8]> {
        self.data(KEY_ROOT_KEY)
    }
    pub fn host_id(&self) -> Result<&str> {
        self.string(KEY_HOST_ID)
    }
    pub fn system_buid(&self) -> Result<&str> {
        self.string(KEY_SYSTEM_BUID)
    }
    pub fn escrow_bag(&self) -> Option<&[u8]> {
        self.dict.data(KEY_ESCROW_BAG)
    }

    /// The record sent to the device: everything except the private keys.
    pub fn public_view(&self) -> Dictionary {
        let mut out = self.dict.clone();
        out.remove(KEY_ROOT_KEY);
        out.remove(KEY_HOST_KEY);
        out
    }

    /// A brand-new identity for a device that reports `device_public_key`.
    pub fn generate(device_public_key_der: &[u8]) -> Result<PairRecord> {
        let root_key = rsa_key()?;
        let host_key = rsa_key()?;
        let root_cert = make_cert(&root_key, &root_key, "xtool", true)?;
        let host_cert = make_cert(&host_key, &root_key, "xtool", false)?;
        let dev_cert = device_cert(device_public_key_der, &root_key)?;

        let dict = plistx::dict_of(|d| {
            d.insert(
                KEY_DEVICE_CERT.into(),
                Value::Data(dev_cert.to_pem().map(|v| v.to_vec()).unwrap_or_default()),
            );
            d.insert(
                KEY_HOST_CERT.into(),
                Value::Data(host_cert.to_pem().map(|v| v.to_vec()).unwrap_or_default()),
            );
            d.insert(
                KEY_ROOT_CERT.into(),
                Value::Data(root_cert.to_pem().map(|v| v.to_vec()).unwrap_or_default()),
            );
            d.insert(
                KEY_ROOT_KEY.into(),
                Value::Data(
                    root_key
                        .private_key_to_pem_pkcs8()
                        .map(|v| v.to_vec())
                        .unwrap_or_default(),
                ),
            );
            d.insert(
                KEY_HOST_KEY.into(),
                Value::Data(
                    host_key
                        .private_key_to_pem_pkcs8()
                        .map(|v| v.to_vec())
                        .unwrap_or_default(),
                ),
            );
            d.insert(
                KEY_HOST_ID.into(),
                Value::from(uuid::Uuid::new_v4().to_string()),
            );
            d.insert(
                KEY_SYSTEM_BUID.into(),
                Value::from(system_buid().unwrap_or_default()),
            );
        });
        Ok(PairRecord { dict })
    }

    /// Merge the fields the device hands back after a successful `Pair`.
    pub fn with_pair_response(&mut self, response: &Dictionary) {
        if let Some(bag) = response.data(KEY_ESCROW_BAG) {
            self.dict
                .insert(KEY_ESCROW_BAG.into(), Value::Data(bag.to_vec()));
        }
    }

    pub fn with_wifi_address(&mut self, address: &str) {
        self.dict.insert(KEY_WIFI_MAC.into(), Value::from(address));
    }
}
