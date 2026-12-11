//! Provisioning: register the device, make sure a certificate, App ID and
//! development profile exist, then hand the pieces to the signer.
//!
//! Bundle ids are rewritten to `XTL-<uuid>.<suffix>`. A personal (free) team is
//! allowed one certificate and no App IDs of its own, so Xtool namespaces every
//! id it registers: the prefix carries the account, the app's own suffix survives,
//! and re-provisioning the same app yields the same id.

use std::ops::Range;
use std::path::Path;

use plist::{Dictionary, Value};

use crate::ds::{AscCertificate, AscClient};
use crate::model::{Certificate, Keypair, Mobileprovision};
use crate::sign::{self, Identity};
use crate::{Error, Result};

pub const ID_PREFIX: &str = "XTL-";
pub const GROUP_PREFIX: &str = "group.";
pub const NAME_PREFIX: &str = "XTool ";

/// The entitlement that asks for the app-groups capability.
pub const APP_GROUPS: &str = "com.apple.security.application-groups";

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

/// A group id with its `group.` prefix and any Xtool prefix removed — the form
/// the portal's records are matched on.
pub fn sanitize_group(id: &str) -> String {
    sanitize(id.strip_prefix(GROUP_PREFIX).unwrap_or(id))
}

/// The group id to register under this account: the App ID's shape, prefixed
/// with `group.`, as upstream's `groupID(fromSanitized:)` builds it.
pub fn group_id(from_sanitized: &str, identity_id: &str) -> String {
    format!("{GROUP_PREFIX}{}", identifier(from_sanitized, identity_id))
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

// ---------- capabilities ----------

/// What an entitlement asks the portal to enable on the App ID.
pub struct Capability {
    pub capability_type: &'static str,
    /// A personal (free) team is allowed to enable this.
    pub is_free: bool,
    pub settings: Vec<crate::ds::CapabilitySetting>,
}

/// One capability setting and the option chosen for it.
fn setting(key: &str, option: &str) -> crate::ds::CapabilitySetting {
    crate::ds::CapabilitySetting {
        key: key.to_owned(),
        options: vec![option.to_owned()],
    }
}

/// The capability an entitlement key asks for.
///
/// The keys are exactly the entitlements upstream's decoder recognises
/// (`EntitlementContainer.supportedTypes`, with its commented-out entries left
/// out), so an entitlement upstream never reads — associated domains, network
/// extensions, data protection — registers no capability here either. Entitlements
/// that are absent from this table carry no capability and survive every filter:
/// `application-identifier`, `get-task-allow`, and the rest.
pub fn capability_for(key: &str) -> Option<Capability> {
    let free = |capability_type: &'static str| {
        Some(Capability {
            capability_type,
            is_free: true,
            settings: Vec::new(),
        })
    };
    let paid = |capability_type: &'static str| {
        Some(Capability {
            capability_type,
            is_free: false,
            settings: Vec::new(),
        })
    };
    match key {
        APP_GROUPS => free("APP_GROUPS"),
        "com.apple.developer.healthkit" => free("HEALTHKIT"),
        "com.apple.developer.homekit" => free("HOMEKIT"),
        "inter-app-audio" => free("INTER_APP_AUDIO"),
        "com.apple.external-accessory.wireless-configuration" => {
            free("WIRELESS_ACCESSORY_CONFIGURATION")
        }
        "aps-environment" => paid("PUSH_NOTIFICATIONS"),
        "com.apple.developer.networking.multipath" => paid("MULTIPATH"),
        "com.apple.networking.vpn.configuration" => paid("PERSONAL_VPN"),
        "com.apple.developer.siri" => paid("SIRIKIT"),
        "com.apple.developer.wifi-aware" => paid("WIFI_AWARE"),
        "com.apple.developer.applesignin" => Some(Capability {
            capability_type: "APPLE_ID_AUTH",
            is_free: false,
            // A primary App ID: the app is its own Sign in with Apple group.
            settings: vec![setting("APPLE_ID_AUTH_APP_CONSENT", "PRIMARY_APP_CONSENT")],
        }),
        _ => None,
    }
}

/// The capabilities an entitlements dictionary asks for, one entry per capability
/// type: the last entitlement for a type wins, as upstream's dictionary build
/// does.
pub fn wanted_capabilities(
    ents: &Dictionary,
) -> Vec<(&'static str, Vec<crate::ds::CapabilitySetting>)> {
    let mut wanted: Vec<(&'static str, Vec<crate::ds::CapabilitySetting>)> = Vec::new();
    for (key, _) in ents {
        if let Some(capability) = capability_for(key) {
            match wanted
                .iter_mut()
                .find(|(existing, _)| *existing == capability.capability_type)
            {
                Some(entry) => entry.1 = capability.settings,
                None => wanted.push((capability.capability_type, capability.settings)),
            }
        }
    }
    wanted
}

/// What to change on an App ID so its capabilities match what was asked for.
#[derive(Debug, PartialEq, Eq)]
pub enum CapabilityChange {
    /// Registered and wanted, but the settings differ, so push the wanted ones.
    Update {
        id: String,
        capability_type: String,
        settings: Vec<crate::ds::CapabilitySetting>,
    },
    /// Registered, not wanted, and the portal allows removing it.
    Delete { id: String },
    /// Wanted and not registered.
    Create {
        capability_type: String,
        settings: Vec<crate::ds::CapabilitySetting>,
    },
}

/// Plan the changes, mirroring upstream's loop over the App ID's capabilities.
///
/// Settings are compared by key and option keys, ignoring the names, descriptions
/// and flags the portal attaches to every setting. Upstream compares whole
/// objects, which can never match a wanted setting built from keys alone, so it
/// PATCHes the same settings on every run; this reaches the same portal state
/// without the endless writes.
pub fn plan_capabilities(
    existing: &[crate::ds::AscCapability],
    wanted: &[(&'static str, Vec<crate::ds::CapabilitySetting>)],
) -> Vec<CapabilityChange> {
    let mut changes = Vec::new();
    for cap in existing {
        let Some(index) = wanted
            .iter()
            .position(|(capability_type, _)| *capability_type == cap.capability_type)
        else {
            // The portal does not allow deleting these.
            if cap.capability_type != "IN_APP_PURCHASE" {
                changes.push(CapabilityChange::Delete { id: cap.id.clone() });
            }
            continue;
        };
        let settings = &wanted[index].1;
        if settings != &cap.settings {
            changes.push(CapabilityChange::Update {
                id: cap.id.clone(),
                capability_type: cap.capability_type.clone(),
                settings: settings.clone(),
            });
        }
    }
    for (capability_type, settings) in wanted {
        if !existing
            .iter()
            .any(|cap| cap.capability_type == *capability_type)
        {
            changes.push(CapabilityChange::Create {
                capability_type: (*capability_type).to_owned(),
                settings: settings.clone(),
            });
        }
    }
    changes
}

/// Drop the capability entitlements a personal team cannot have, the way
/// upstream does before registering an app: entitlements that name no capability
/// stay, free capabilities stay, the rest are dropped — and the signature is
/// written from the filtered set, so the app never asks for what it cannot get.
/// A personal team gets one app group.
pub fn filter_free_team(ents: &Dictionary, bundle_id: &str) -> Result<Dictionary> {
    let kept: Dictionary = ents
        .iter()
        .filter(|(key, _)| capability_for(key).is_none_or(|capability| capability.is_free))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let groups = kept
        .get(APP_GROUPS)
        .and_then(|value| value.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_string())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if groups.len() > 1 {
        return Err(Error::msg(format!(
            "App '{bundle_id}' requests multiple app groups: {}, which is not permitted when \
             using a free team.",
            groups.join(", ")
        )));
    }
    Ok(kept)
}

// ---------- app groups ----------

/// The app-group entities an app's entitlements name. Upstream creates them and
/// attaches them to the App ID through the legacy portal, which only an Xcode
/// session can reach; an API key has no route for them, and the portal decides.
pub struct AppGroups {
    client: crate::ds::LegacyClient,
    adsid: String,
    session: String,
    team_id: String,
    identity_id: String,
}

impl AppGroups {
    /// The manager a token can reach: the legacy actions live on the session's
    /// portal, and an API key's token has no session to sign them with.
    pub fn for_token(token: &crate::ds::AuthToken) -> Result<Option<Self>> {
        match token {
            crate::ds::AuthToken::XcodeSession {
                adsid,
                token: session,
                team_id: Some(team_id),
                ..
            } => Ok(Some(Self {
                client: crate::ds::LegacyClient::new()?,
                adsid: adsid.clone(),
                session: session.clone(),
                team_id: team_id.clone(),
                identity_id: token.identity_id(),
            })),
            _ => Ok(None),
        }
    }

    /// Create the entities that are missing, attach them all to the App ID, and
    /// return the ids the entitlement must name — upstream's
    /// `DeveloperServicesAssignAppGroupsOperation`.
    pub async fn assign(&self, app_id_id: &str, groups: &[String]) -> Result<Vec<String>> {
        let existing = self
            .client
            .app_groups(&self.adsid, &self.session, &self.team_id)
            .await?;
        let mut chosen = Vec::new();
        for id in groups {
            let sanitized = sanitize_group(id);
            let found = existing
                .iter()
                .find(|group| sanitize_group(&group.group_id) == sanitized);
            chosen.push(match found {
                Some(group) => group.clone(),
                None => {
                    self.client
                        .add_app_group(
                            &self.adsid,
                            &self.session,
                            &self.team_id,
                            &group_name(&sanitized),
                            &group_id(&sanitized, &self.identity_id),
                        )
                        .await?
                }
            });
        }
        let ids: Vec<&str> = chosen.iter().map(|group| group.id.as_str()).collect();
        self.client
            .assign_app_groups(&self.adsid, &self.session, &self.team_id, app_id_id, &ids)
            .await?;
        Ok(chosen.into_iter().map(|group| group.group_id).collect())
    }
}

/// The app groups an entitlements dictionary names, when it names any.
fn app_group_ids(ents: &Dictionary) -> Option<Vec<String>> {
    let ids: Vec<String> = ents
        .get(APP_GROUPS)?
        .as_array()?
        .iter()
        .filter_map(Value::as_string)
        .map(str::to_owned)
        .collect();
    (!ids.is_empty()).then_some(ids)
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
pub(crate) async fn ensure_bundle_id(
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

/// Make the App ID's capabilities match what the entitlements ask for: enable
/// what is missing, fix what has drifted, and drop what is no longer wanted.
async fn ensure_capabilities(
    client: &AscClient,
    app_id_id: &str,
    entitlements: &Dictionary,
) -> Result<()> {
    let wanted = wanted_capabilities(entitlements);
    let existing = client.capabilities(app_id_id).await?;
    for change in plan_capabilities(&existing, &wanted) {
        match change {
            CapabilityChange::Update {
                id,
                capability_type,
                settings,
            } => {
                client
                    .update_capability(&id, &capability_type, &settings)
                    .await?
            }
            CapabilityChange::Delete { id } => client.delete_capability(&id).await?,
            CapabilityChange::Create {
                capability_type,
                settings,
            } => {
                client
                    .create_capability(app_id_id, &capability_type, &settings)
                    .await?
            }
        }
    }
    Ok(())
}

/// Give the App ID a development profile, replacing the single profile an
/// earlier run left behind.
async fn create_profile(
    client: &AscClient,
    identity: &Identity,
    app_id_id: &str,
    bundle_id: &str,
) -> Result<Provisioned> {
    // An App ID holding exactly one profile from an earlier run gets it replaced:
    // that profile may not name the current certificate. Several profiles belong
    // to the user, so they are left alone.
    let existing = client.profiles_of_bundle_id(bundle_id).await?;
    if existing.len() == 1 {
        let profile = client.profile(&existing[0]).await?;
        if profile.name() == format!("XTL profile {app_id_id}") {
            client.delete_profile(&existing[0]).await?;
        }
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
            app_id_id,
            &certificate_ids,
            &device_ids,
        )
        .await?;
    let der = created
        .der
        .ok_or_else(|| Error::msg("Apple returned a profile with no content"))?;
    Ok(Provisioned {
        bundle_id: bundle_id.to_owned(),
        profile: Mobileprovision::from_der(&der)?,
    })
}

/// Where to provision: the account, its team, and what that team allows.
pub struct Portal<'a> {
    pub client: &'a AscClient,
    /// The App Store Connect identity that issues App IDs, as an id string.
    pub identity_id: &'a str,
    pub team_id: Option<&'a str>,
    /// A personal team: one certificate, no App IDs of its own, reduced
    /// entitlements.
    pub is_free: bool,
    /// The app-group portal, which only a session account can reach.
    pub groups: Option<&'a AppGroups>,
}

/// Provision a built bundle and its app extensions: register the device, secure a
/// certificate, give every bundle an App ID, the capabilities its entitlements
/// ask for, and a profile, then rewrite each bundle to sign as the id it was
/// issued.
///
/// The caller signs with the returned identity and the app's profile; a nested
/// bundle signs with the profile written into it, which is where signing looks.
pub async fn provision_app(
    app_dir: &Path,
    portal: &Portal<'_>,
    device: Option<(&str, &str)>,
    confirm_revocation: &mut dyn FnMut(&[AscCertificate]) -> Result<bool>,
) -> Result<(Identity, Provisioned)> {
    let client = portal.client;
    if let Some((name, udid)) = device {
        ensure_device(client, name, udid).await?;
    }
    let identity =
        ensure_certificate(client, portal.team_id, portal.is_free, confirm_revocation).await?;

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
        let bundle_id = sign::bundle_id_of(dir)?;
        // What the bundle declares is what the portal is asked to authorise; a
        // bundle that declares nothing asks for no capabilities.
        let mut entitlements = sign::declared_entitlements(dir)?.unwrap_or_default();
        if portal.is_free {
            // A personal team signs with the reduced set, so the signature asks
            // for what the issued profile can actually grant.
            let filtered = filter_free_team(&entitlements, &bundle_id)?;
            if filtered.len() != entitlements.len() {
                sign::write_entitlements(dir, &sign::executable_of(dir)?, &filtered)?;
            }
            entitlements = filtered;
        }
        let app_id_id = ensure_bundle_id(client, &bundle_id, portal.identity_id).await?;
        ensure_capabilities(client, &app_id_id, &entitlements).await?;
        // The groups the app names are entities of their own: create them on the
        // portal, attach them to the App ID, and sign the ids the portal issued.
        if let (Some(groups), Some(names)) = (portal.groups, app_group_ids(&entitlements)) {
            let issued = groups.assign(&app_id_id, &names).await?;
            if issued != names {
                entitlements.insert(
                    APP_GROUPS.to_owned(),
                    Value::Array(issued.iter().map(|id| Value::from(id.as_str())).collect()),
                );
                sign::write_entitlements(dir, &sign::executable_of(dir)?, &entitlements)?;
            }
        }
        let provisioned = create_profile(
            client,
            &identity,
            &app_id_id,
            &identifier(&sanitize(&bundle_id), portal.identity_id),
        )
        .await?;
        retarget_bundle(dir, &provisioned)?;
        if app.is_none() {
            app = Some(provisioned);
        }
    }
    Ok((identity, app.expect("the app bundle is always provisioned")))
}

/// Give a bundle's Info.plist the id it is signed under. Identifiers iOS
/// checks against the bundle id move with it: background task ids must
/// start with the bundle id, so `com.example.app.refresh` becomes
/// `XTL-<team>.com.example.app.refresh` and iOS still accepts them.
pub fn rename_bundle(info: &mut plist::Dictionary, bundle_id: &str) {
    let old = info
        .get("CFBundleIdentifier")
        .and_then(Value::as_string)
        .map(str::to_owned);
    info.insert("CFBundleIdentifier".to_owned(), Value::from(bundle_id));
    let Some(old) = old.filter(|old| old != bundle_id) else {
        return;
    };
    if let Some(Value::Array(ids)) = info.get_mut("BGTaskSchedulerPermittedIdentifiers") {
        for id in ids.iter_mut() {
            let renamed = id
                .as_string()
                .and_then(|text| text.strip_prefix(old.as_str()))
                .filter(|rest| rest.starts_with('.'))
                .map(|rest| format!("{bundle_id}{rest}"));
            if let Some(renamed) = renamed {
                *id = Value::from(renamed);
            }
        }
    }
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
    rename_bundle(dict, &provisioned.bundle_id);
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
