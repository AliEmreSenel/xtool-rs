//! Code-signing model: certificates, keypairs, provisioning profiles.

use std::path::Path;

use base64::Engine as _;
use openssl::cms::{CMSOptions, CmsContentInfo};
use openssl::hash::MessageDigest;
use openssl::pkey::{PKey, Private};
use openssl::x509::{X509NameBuilder, X509ReqBuilder};
use plist::Dictionary;
use x509_parser::prelude::{FromDer, X509Certificate};

use crate::plistx::DictExt;
use crate::{Error, Result};

/// A parsed X.509 code-signing certificate, kept in DER.
#[derive(Debug, Clone)]
pub struct Certificate {
    der: Vec<u8>,
    common_name: String,
    team_id: Option<String>,
    serial: Vec<u8>,
    not_before: i64,
    not_after: i64,
}

impl Certificate {
    pub fn from_der(der: &[u8]) -> Result<Self> {
        let (_, cert) = X509Certificate::from_der(der)
            .map_err(|e| Error::msg(format!("invalid certificate DER: {e}")))?;
        let subject = cert.subject();
        let common_name = subject
            .iter_common_name()
            .next()
            .and_then(|a| a.as_str().ok())
            .map(str::to_owned)
            .ok_or_else(|| Error::msg("certificate has no common name"))?;
        let team_id = subject
            .iter_organizational_unit()
            .next()
            .and_then(|a| a.as_str().ok())
            .map(str::to_owned);
        Ok(Self {
            der: der.to_vec(),
            common_name,
            team_id,
            serial: cert.tbs_certificate.serial.to_bytes_be(),
            not_before: cert.validity().not_before.timestamp(),
            not_after: cert.validity().not_after.timestamp(),
        })
    }

    pub fn from_pem(pem: &str) -> Result<Self> {
        Self::from_der(&openssl::x509::X509::from_pem(pem.as_bytes())?.to_der()?)
    }

    /// Accepts DER or PEM, sniffed from the leading bytes.
    pub fn from_path(path: &Path) -> Result<Self> {
        let bytes = std::fs::read(path)?;
        if bytes.starts_with(b"-----") {
            Self::from_pem(&String::from_utf8_lossy(&bytes))
        } else {
            Self::from_der(&bytes)
        }
    }

    pub fn der(&self) -> &[u8] {
        &self.der
    }

    pub fn pem(&self) -> String {
        pem_block("CERTIFICATE", &self.der)
    }

    /// e.g. "Apple Development: Jane Doe (ABCDE12345)"
    pub fn common_name(&self) -> &str {
        &self.common_name
    }

    /// The `OU` field, which is the 10-character team identifier.
    pub fn team_id(&self) -> Option<&str> {
        self.team_id.as_deref()
    }

    /// Big-endian hex. Leading zero *bytes* are dropped but a leading zero
    /// *nibble* is kept: Apple renders serials as `03AB…`, not `3AB…` (#305).
    pub fn serial_hex(&self) -> String {
        let bytes = self
            .serial
            .iter()
            .copied()
            .skip_while(|b| *b == 0)
            .collect::<Vec<_>>();
        hex::encode_upper(&bytes)
    }

    /// Numeric comparison, so case and leading zeros are irrelevant. This is how
    /// a serial reported by the App Store Connect API matches a local certificate.
    pub fn has_serial_number(&self, serial: &str) -> bool {
        let norm = |s: &str| s.to_uppercase().trim_start_matches('0').to_owned();
        norm(serial) == self.serial_hex()
    }

    pub fn not_before(&self) -> i64 {
        self.not_before
    }

    pub fn not_after(&self) -> i64 {
        self.not_after
    }

    pub fn is_expired(&self, now: i64) -> bool {
        now > self.not_after
    }

    pub fn was_issued_before(&self, other: &Self) -> bool {
        self.not_before < other.not_before
    }
}

/// RSA-2048 keypair; Apple issues developer certificates for RSA keys.
///
/// Uses OpenSSL rather than a pure-Rust key generator: the app already needs
/// OpenSSL for PKCS#7 profiles and device TLS, and the `aws_lc_rs` backend
/// rcgen would require is a C toolchain dependency we would rather not add.
pub struct Keypair {
    key: PKey<Private>,
}

impl Keypair {
    pub fn generate() -> Result<Self> {
        Ok(Self {
            key: PKey::from_rsa(openssl::rsa::Rsa::generate(2048)?)?,
        })
    }

    /// Load a PKCS#8 private key (the format [`Keypair::private_key_pem`] writes).
    pub fn from_pem(pem: &str) -> Result<Self> {
        Ok(Self {
            key: PKey::private_key_from_pem(pem.as_bytes())?,
        })
    }

    pub fn private_key_pem(&self) -> Result<String> {
        utf8(self.key.private_key_to_pem_pkcs8()?)
    }

    /// Certificate signing request for Apple to sign.
    pub fn generate_csr(&self, common_name: &str, country: &str) -> Result<String> {
        let mut name = X509NameBuilder::new()?;
        name.append_entry_by_text("CN", common_name)?;
        name.append_entry_by_text("C", country)?;
        let subject = name.build();

        let mut request = X509ReqBuilder::new()?;
        request.set_subject_name(&subject)?;
        request.set_pubkey(&self.key)?;
        request.sign(&self.key, MessageDigest::sha256())?;
        utf8(request.build().to_pem()?)
    }
}

fn utf8(bytes: Vec<u8>) -> Result<String> {
    String::from_utf8(bytes).map_err(|e| Error::msg(format!("PEM is not valid UTF-8: {e}")))
}

fn pem_block(ty: &str, der: &[u8]) -> String {
    let b64 = base64::engine::general_purpose::STANDARD.encode(der);
    let mut out = format!("-----BEGIN {ty}-----\n");
    for chunk in b64.as_bytes().chunks(64) {
        out.push_str(std::str::from_utf8(chunk).unwrap_or_default());
        out.push('\n');
    }
    out.push_str(&format!("-----END {ty}-----\n"));
    out
}

/// A decoded `.mobileprovision` profile: a PKCS#7 bundle wrapping a plist.
#[derive(Clone)]
pub struct Mobileprovision {
    der: Vec<u8>,
    payload: Dictionary,
}

impl Mobileprovision {
    pub fn from_der(der: &[u8]) -> Result<Self> {
        let mut cms = CmsContentInfo::from_der(der)
            .map_err(|e| Error::msg(format!("invalid profile (not PKCS#7): {e}")))?;
        let mut payload = Vec::new();
        // The signing chain runs up to Apple's root, which we do not ship, so the
        // signer certificate is taken at face value: the payload is only used to
        // pick a matching certificate, never to grant a privilege. The signer is
        // found among the certificates the profile itself carries, so `NOINTERN`
        // must stay off — without it there is nothing to verify the digest with.
        cms.verify(
            None,
            None,
            None,
            Some(&mut payload),
            CMSOptions::NO_SIGNER_CERT_VERIFY | CMSOptions::NOCRL,
        )
        .map_err(|e| Error::msg(format!("cannot unwrap profile: {e}")))?;
        let payload = crate::plistx::expect_dict(crate::plistx::decode(&payload)?)?;
        Ok(Self {
            der: der.to_vec(),
            payload,
        })
    }

    pub fn from_path(path: &Path) -> Result<Self> {
        Self::from_der(&std::fs::read(path)?)
    }

    pub fn der(&self) -> &[u8] {
        &self.der
    }

    pub fn payload(&self) -> &Dictionary {
        &self.payload
    }

    pub fn name(&self) -> &str {
        self.payload.str("Name").unwrap_or("<unnamed profile>")
    }

    pub fn uuid(&self) -> &str {
        self.payload.str("UUID").unwrap_or_default()
    }

    pub fn team_ids(&self) -> Vec<&str> {
        self.payload
            .array("TeamIdentifier")
            .map(|a| a.iter().filter_map(|v| v.as_string()).collect())
            .unwrap_or_default()
    }

    pub fn creation_date(&self) -> Option<i64> {
        self.payload.timestamp("CreationDate")
    }

    pub fn expiration_date(&self) -> Option<i64> {
        self.payload.timestamp("ExpirationDate")
    }

    pub fn is_expired(&self, now: i64) -> bool {
        self.expiration_date().is_some_and(|t| now > t)
    }

    pub fn provisioned_devices(&self) -> Vec<&str> {
        self.payload
            .array("ProvisionedDevices")
            .map(|a| a.iter().filter_map(|v| v.as_string()).collect())
            .unwrap_or_default()
    }

    /// DER of every certificate this profile authorises.
    pub fn certificates(&self) -> Result<Vec<Certificate>> {
        self.payload
            .array("DeveloperCertificates")
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_data())
                    .map(Certificate::from_der)
                    .collect()
            })
            .transpose()?
            .ok_or_else(|| Error::msg("profile has no DeveloperCertificates"))
    }

    /// The entitlements the profile grants, verbatim.
    pub fn entitlements(&self) -> Dictionary {
        self.payload
            .dict("Entitlements")
            .cloned()
            .unwrap_or_default()
    }

    pub fn get_application_identifier(&self) -> Option<String> {
        self.entitlements()
            .str("application-identifier")
            .map(str::to_owned)
            .or_else(|| self.payload.str("AppIdentifierPrefix").map(str::to_owned))
    }

    /// True when this profile authorises `bundle_id`.
    ///
    /// `application-identifier` is `<team>.<bundle-id>`, so the team prefix is
    /// not part of the comparison, and a trailing `*` is a wildcard that covers
    /// any deeper suffix — that is how a development profile authorises every
    /// app an account builds.
    pub fn name_matches_bundle(&self, bundle_id: &str) -> bool {
        let entitlements = self.entitlements();
        let Some(id) = entitlements.str("application-identifier") else {
            return false;
        };
        let id = id.split_once('.').map(|(_, rest)| rest).unwrap_or(id);
        if id == bundle_id {
            return true;
        }
        match id.strip_suffix('*') {
            // "com.example.*" covers "com.example.app"; the dot is part of the
            // prefix, so "com.example.*" does not cover "com.examplefoo".
            Some(prefix) => bundle_id
                .strip_prefix(prefix)
                .is_some_and(|rest| !rest.is_empty()),
            None => false,
        }
    }

    pub fn covers_device(&self, udid: &str) -> bool {
        self.provisioned_devices().contains(&udid)
    }

    /// The certificate in this profile that `identity` corresponds to, if any.
    pub fn matches_certificate(&self, cert: &Certificate) -> Result<bool> {
        Ok(self.certificates()?.iter().any(|c| c.der() == cert.der()))
    }
}
