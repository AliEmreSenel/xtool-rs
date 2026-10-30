//! Provisioning: register the device, make sure a certificate, App ID and
//! development profile exist, then hand the pieces to the signer.
//!
//! Bundle ids are rewritten to `XTL-<uuid>.<suffix>`. A personal (free) team is
//! allowed one certificate and no App IDs of its own, so Xtool namespaces every
//! id it registers: the prefix carries the account, the app's own suffix survives,
//! and re-provisioning the same app yields the same id.

use std::ops::Range;
use std::path::Path;

use plist::Value;

use crate::ds::{AscCertificate, AscClient};
use crate::model::{Certificate, Keypair, Mobileprovision};
use crate::sign::{self, Identity};
use crate::{Error, Result};

pub const ID_PREFIX: &str = "XTL-";
pub const GROUP_PREFIX: &str = "group.";
pub const NAME_PREFIX: &str = "XTool ";

/// The part of a bundle id that survives a rewrite. An id that already carries
/// the prefix loses its first component, so provisioning an already provisioned
/// id is stable and keeps the account's uuid up to date.
pub fn sanitize(identifier: &str) -> String {
    if identifier.starts_with(ID_PREFIX) {
        identifier.split('.').skip(1).collect::<Vec<_>>().join(".")
    } else {
        identifier.to_owned()
    }
}

/// The id to register: the prefix, the account's uuid, and the app's suffix.
/// `identity_id` identifies the token in use — an API key's issuer id, or the
/// team id of an Xcode session.
pub fn identifier(from_sanitized: &str, identity_id: &str) -> String {
    let uuid = identity_id
        .split('-')
        .next()
        .unwrap_or_default()
        .to_uppercase();
    format!("{ID_PREFIX}{uuid}.{from_sanitized}")
}

/// Dots become spaces: the portal shows a name, not an identifier.
pub fn safeify(identifier: &str) -> String {
    identifier.replace('.', " ")
}

pub fn app_name(from_sanitized: &str) -> String {
    format!("{NAME_PREFIX}{}", safeify(from_sanitized))
}

pub fn group_name(from_sanitized: &str) -> String {
    format!("{NAME_PREFIX}group {}", safeify(from_sanitized))
}

/// One bundle's provisioned state: the id it must sign as, and the profile that
/// authorises it.
pub struct Provisioned {
    pub bundle_id: String,
    pub profile: Mobileprovision,
}

/// Register `udid` unless the portal already knows it. Registering twice answers
/// 409; checking first keeps that case out of the error path.
pub async fn ensure_device(client: &AscClient, name: &str, udid: &str) -> Result<()> {
    if client
        .devices()
        .await?
        .iter()
        .any(|device| device.udid == udid)
    {
        return Ok(());
    }
    client.register_device(name, udid).await?;
    Ok(())
}

/// A development certificate for `team_id`, created when the portal has none that
/// matches a saved identity. A personal team holds one certificate, so replacing
/// one there revokes the rest and needs consent; a paid team is left alone.
pub async fn ensure_certificate(
    client: &AscClient,
    team_id: Option<&str>,
    is_free: bool,
    confirm_revocation: &mut dyn FnMut(&[AscCertificate]) -> Result<bool>,
) -> Result<Identity> {
    let certificates = client.certificates().await?;
    let mut identities = sign::load_identities();
    if let Some(index) = identities.iter().position(|identity| {
        team_id.is_none_or(|team| identity.team_id == team)
            && certificates.iter().any(|certificate| {
                identity
                    .certificate
                    .has_serial_number(&certificate.serial_number)
            })
    }) {
        let identity = identities.remove(index);
        // The portal's record is what makes a certificate usable: a saved key
        // whose certificate was revoked, renamed, or expired signs nothing.
        if let Some(portal) = certificates.iter().find(|certificate| {
            identity
                .certificate
                .has_serial_number(&certificate.serial_number)
        }) {
            if !expired(&portal.expiration_date) {
                return Ok(identity);
            }
            if is_free {
                client.revoke_certificate(&portal.id).await?;
            }
        }
    }

    if is_free && !certificates.is_empty() {
        if !confirm_revocation(&certificates)? {
            return Err(Error::msg("revoking the team's certificates was declined"));
        }
        for certificate in &certificates {
            client.revoke_certificate(&certificate.id).await?;
        }
    }
    create_certificate(client, team_id).await
}

/// Make a key, have Apple sign it, and persist the pair so the next build reuses
/// it. Apple requires RSA-2048 for developer certificates.
async fn create_certificate(client: &AscClient, team_id: Option<&str>) -> Result<Identity> {
    let keypair = Keypair::generate()?;
    let csr = keypair.generate_csr("xtool", "US")?;
    let created = client.create_certificate(&csr).await?;
    let der = created
        .der
        .as_deref()
        .ok_or_else(|| Error::msg("Apple returned a certificate with no content"))?;
    let certificate = Certificate::from_der(der)?;
    let key_pem = keypair.private_key_pem()?;
    // The certificate's own `OU` is the team; the token's is only a fallback.
    let team = certificate
        .team_id()
        .map(str::to_owned)
        .or_else(|| team_id.map(str::to_owned))
        .ok_or_else(|| Error::msg("the certificate carries no team identifier"))?;
    sign::save_identity(&team, &certificate.pem(), &key_pem)?;
    Ok(Identity {
        team_id: team,
        certificate,
        key_pem,
    })
}

/// Register the app's App ID, if it is missing, and return its portal id.
async fn ensure_bundle_id(
    client: &AscClient,
    bundle_id: &str,
    identity_id: &str,
) -> Result<String> {
    let sanitized = sanitize(bundle_id);
    let new_id = identifier(&sanitized, identity_id);
    if let Some(existing) = client
        .bundle_ids()
        .await?
        .into_iter()
        .find(|id| id.bundle_id == new_id)
    {
        return Ok(existing.id);
    }
    Ok(client
        .create_bundle_id(&app_name(&sanitized), &new_id)
        .await?
        .id)
}

/// Give one bundle an App ID and a development profile. The profile covers every
/// registered device and the certificate just secured, which is what lets one
/// build run on any device the team knows.
pub async fn ensure_profile(
    client: &AscClient,
    identity: &Identity,
    bundle_id: &str,
    identity_id: &str,
) -> Result<Provisioned> {
    let app_id_id = ensure_bundle_id(client, bundle_id, identity_id).await?;

    // An App ID holding exactly one profile from an earlier run gets it replaced:
    // that profile may not name the current certificate. Several profiles belong
    // to the user, so they are left alone.
    let existing: Vec<String> = client
        .profiles()
        .await?
        .into_iter()
        .filter(|profile| profile.bundle_id.as_deref() == Some(app_id_id.as_str()))
        .map(|profile| profile.id)
        .collect();
    if existing.len() == 1 {
        client.delete_profile(&existing[0]).await?;
    }

    // Serials are matched locally: the API lists them with a leading zero nibble
    // ("0E41…") but its filter only matches without it ("E41…").
    let certificates = client.certificates().await?;
    let certificate_ids: Vec<&str> = certificates
        .iter()
        .filter(|certificate| {
            identity
                .certificate
                .has_serial_number(&certificate.serial_number)
        })
        .map(|certificate| certificate.id.as_str())
        .collect();
    let devices = client.devices().await?;
    let device_ids: Vec<&str> = devices.iter().map(|device| device.id.as_str()).collect();

    let created = client
        .create_profile(
            &format!("XTL profile {app_id_id}"),
            &app_id_id,
            &certificate_ids,
            &device_ids,
        )
        .await?;
    let der = created
        .der
        .ok_or_else(|| Error::msg("Apple returned a profile with no content"))?;
    Ok(Provisioned {
        bundle_id: identifier(&sanitize(bundle_id), identity_id),
        profile: Mobileprovision::from_der(&der)?,
    })
}

/// Provision a built bundle and its app extensions: register the device, secure a
/// certificate, give every bundle an App ID and a profile, and rewrite each bundle
/// to sign as the id it was issued.
///
/// The caller signs with the returned identity and the app's profile; a nested
/// bundle signs with the profile written into it, which is where signing looks.
pub async fn provision_app(
    app_dir: &Path,
    client: &AscClient,
    identity_id: &str,
    team_id: Option<&str>,
    is_free: bool,
    device: Option<(&str, &str)>,
    confirm_revocation: &mut dyn FnMut(&[AscCertificate]) -> Result<bool>,
) -> Result<(Identity, Provisioned)> {
    if let Some((name, udid)) = device {
        ensure_device(client, name, udid).await?;
    }
    let identity = ensure_certificate(client, team_id, is_free, confirm_revocation).await?;

    let mut bundles = vec![app_dir.to_path_buf()];
    for dir in ["PlugIns", "Extensions"] {
        let Ok(entries) = std::fs::read_dir(app_dir.join(dir)) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() && path.extension().and_then(|e| e.to_str()) == Some("appex") {
                bundles.push(path);
            }
        }
    }

    let mut app = None;
    for dir in &bundles {
        let provisioned =
            ensure_profile(client, &identity, &sign::bundle_id_of(dir)?, identity_id).await?;
        retarget_bundle(dir, &provisioned)?;
        if app.is_none() {
            app = Some(provisioned);
        }
    }
    Ok((identity, app.expect("the app bundle is always provisioned")))
}

/// Point a bundle at the id it was issued and carry its profile inside it, the way
/// Xcode's bundles do.
pub fn retarget_bundle(dir: &Path, provisioned: &Provisioned) -> Result<()> {
    let path = dir.join("Info.plist");
    let mut value = plist::Value::from_file(&path)
        .map_err(|e| Error::msg(format!("cannot read {}: {e}", path.display())))?;
    let dict = value
        .as_dictionary_mut()
        .ok_or_else(|| Error::msg(format!("{} is not a plist dictionary", path.display())))?;
    dict.insert(
        "CFBundleIdentifier".to_owned(),
        Value::from(provisioned.bundle_id.as_str()),
    );
    value.to_file_xml(&path)?;
    std::fs::write(
        dir.join("embedded.mobileprovision"),
        provisioned.profile.der(),
    )?;
    Ok(())
}

/// True when an App Store Connect timestamp is in the past. An unparseable
/// timestamp is treated as usable: a wrong guess should not revoke a certificate.
fn expired(timestamp: &str) -> bool {
    match parse_epoch(timestamp) {
        Some(at) => at <= crate::gs::apptokens::now(),
        None => false,
    }
}

/// Parse `2026-11-05T12:22:10.000Z` by hand: the format is fixed, and a date
/// crate is not worth adding for one field.
pub fn parse_epoch(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    if bytes.len() < 19
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let number = |range: Range<usize>| text[range].parse::<i64>().ok();
    let (year, month, day) = (number(0..4)?, number(5..7)?, number(8..10)?);
    let (hour, minute, second) = (number(11..13)?, number(14..16)?, number(17..19)?);
    Some(days_from_civil(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second)
}

/// Days since the Unix epoch for a proleptic Gregorian date.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}
