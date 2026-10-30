//! App Store Connect: certificates, devices, bundle identifiers, profiles.
//!
//! In API-key mode this is a plain OpenAPI client against
//! `api.appstoreconnect.apple.com`. In Xcode-session mode the same resource
//! paths are served by the legacy `developerservices2.apple.com` endpoint, with
//! the token in `X-Apple-GS-Token`; that endpoint only answers reads, so writes
//! report [`crate::Error::Unsupported`] there.

use base64::Engine as _;
use serde_json::{json, Value as Json};

use crate::gs::anisette::{DeviceInfo, XCODE_APP_INFO, XCODE_VERSION, XCODE_VERSION_KEY};
use crate::model::Mobileprovision;
use crate::{Error, Result};

use super::jwt::{JwtSigner, AUDIENCE, DEFAULT_TTL};
use super::AuthToken;

const ASC_BASE: &str = "https://api.appstoreconnect.apple.com";
const SESSION_BASE: &str = "https://developerservices2.apple.com/services/QH65B2";

/// A certificate as App Store Connect describes it.
#[derive(Debug, Clone)]
pub struct AscCertificate {
    pub id: String,
    pub serial_number: String,
    pub name: String,
    pub certificate_type: String,
    pub expiration_date: String,
    /// Decoded DER, when the response carried `certificateContent`.
    pub der: Option<Vec<u8>>,
}

#[derive(Debug, Clone)]
pub struct AscDevice {
    pub id: String,
    pub udid: String,
    pub name: String,
    pub status: String,
}

#[derive(Debug, Clone)]
pub struct AscBundleId {
    pub id: String,
    pub bundle_id: String,
    pub name: String,
    pub platform: String,
}

#[derive(Debug, Clone)]
pub struct AscProfile {
    pub id: String,
    pub name: String,
    pub profile_type: String,
    pub expiration_date: String,
    /// The bundle id this profile covers, when the response included it.
    pub bundle_id: Option<String>,
    pub der: Option<Vec<u8>>,
}

/// One setting on a capability, and the option keys chosen for it. The portal
/// answers with names, descriptions and flags on top of these; only the keys are
/// sent back, and only the keys decide whether a capability needs a write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilitySetting {
    pub key: String,
    pub options: Vec<String>,
}

/// A capability registered on an App ID.
#[derive(Debug, Clone)]
pub struct AscCapability {
    pub id: String,
    pub capability_type: String,
    pub settings: Vec<CapabilitySetting>,
}

enum Mode {
    Key {
        signer: JwtSigner,
    },
    Session {
        token: String,
        adsid: String,
        device: DeviceInfo,
    },
}

pub struct AscClient {
    http: reqwest::Client,
    mode: Mode,
}

impl AscClient {
    pub fn from_token(token: &AuthToken) -> Result<Self> {
        let mode = match token {
            AuthToken::Key {
                key_id,
                issuer_id,
                private_key_pem,
                ..
            } => Mode::Key {
                signer: JwtSigner::from_pem(private_key_pem, key_id, issuer_id)?,
            },
            AuthToken::XcodeSession {
                token: session,
                adsid,
                ..
            } => Mode::Session {
                token: session.clone(),
                adsid: adsid.clone(),
                device: DeviceInfo::load()?,
            },
        };
        Ok(Self {
            http: reqwest::Client::new(),
            mode,
        })
    }

    pub fn is_read_only(&self) -> bool {
        matches!(self.mode, Mode::Session { .. })
    }

    fn headers_for(&self, method: &str) -> Result<Vec<(String, String)>> {
        match &self.mode {
            Mode::Key { signer } => Ok(vec![(
                "Authorization".to_owned(),
                format!("Bearer {}", signer.token(AUDIENCE, DEFAULT_TTL)?),
            )]),
            Mode::Session {
                token,
                adsid,
                device,
            } => {
                let mut headers = vec![
                    ("X-Apple-GS-Token".to_owned(), token.clone()),
                    ("X-Apple-I-Identity-Id".to_owned(), adsid.clone()),
                    ("X-Apple-App-Info".to_owned(), XCODE_APP_INFO.to_owned()),
                    (XCODE_VERSION_KEY.to_owned(), XCODE_VERSION.to_owned()),
                    ("User-Agent".to_owned(), "Xcode".to_owned()),
                ];
                headers.extend(device.dictionary());
                // The session endpoint tunnels writes as a GET with an override.
                if method != "GET" {
                    headers.push(("X-HTTP-Method-Override".to_owned(), method.to_owned()));
                }
                Ok(headers)
            }
        }
    }

    fn base(&self) -> &'static str {
        match self.mode {
            Mode::Key { .. } => ASC_BASE,
            Mode::Session { .. } => SESSION_BASE,
        }
    }

    fn reject_write(&self, what: &str) -> Result<()> {
        if self.is_read_only() {
            return Err(Error::msg(format!(
                "cannot {what} with an Xcode session: the endpoint is read-only. Use an App \
                 Store Connect API key: `xtool auth login --key <key.p8> --issuer <issuer>`"
            )));
        }
        Ok(())
    }

    /// One request; returns the response `data`.
    async fn request(
        &self,
        method: &str,
        path: &str,
        query: &[(&str, &str)],
        body: Option<Json>,
    ) -> Result<Json> {
        let url = format!("{}{}", self.base(), path);
        let query_string = serde_json::to_string(&query)
            .map(|_| {
                url::form_urlencoded::Serializer::new(String::new())
                    .extend_pairs(query.iter().map(|(k, v)| (*k, *v)))
                    .finish()
            })
            .unwrap_or_default();
        let full = if query_string.is_empty() {
            url.clone()
        } else {
            format!("{url}?{query_string}")
        };
        let mut builder = self.http.request(
            reqwest::Method::from_bytes(method.as_bytes())
                .map_err(|e| Error::msg(format!("invalid HTTP method: {e}")))?,
            &full,
        );
        for (key, value) in self.headers_for(method)? {
            builder = builder.header(key, value);
        }
        if let Some(body) = body {
            builder = builder.json(&body);
        }
        let response = builder.send().await?;
        let status = response.status();
        let text = response.text().await?;
        if !status.is_success() {
            return Err(Error::Api {
                status: status.as_u16(),
                url,
                body: text,
            });
        }
        let value: Json = serde_json::from_str(&text).map_err(|e| {
            Error::msg(format!("developer services returned non-JSON: {e}\n{text}"))
        })?;
        if let Some(errors) = value.get("errors").and_then(Json::as_array) {
            let first = errors
                .first()
                .and_then(|e| e.get("detail").and_then(Json::as_str))
                .unwrap_or("unknown error");
            return Err(Error::msg(format!("developer services: {first}")));
        }
        Ok(value)
    }

    /// Follow `links.next` (a path+query on the same host) collecting `data`.
    async fn paginate(&self, path: &str, query: &[(&str, &str)]) -> Result<Vec<Json>> {
        let mut items = Vec::new();
        let mut next: Option<String> = None;
        loop {
            let value = match &next {
                Some(cursor) => {
                    let url = format!("{}{}", self.base(), cursor);
                    let mut builder = self.http.get(&url);
                    for (key, v) in self.headers_for("GET")? {
                        builder = builder.header(key, v);
                    }
                    let response = builder.send().await?;
                    let status = response.status();
                    let text = response.text().await?;
                    if !status.is_success() {
                        return Err(Error::Api {
                            status: status.as_u16(),
                            url,
                            body: text,
                        });
                    }
                    serde_json::from_str(&text)?
                }
                None => self.request("GET", path, query, None).await?,
            };
            if let Some(data) = value.get("data").and_then(Json::as_array) {
                items.extend(data.iter().cloned());
            }
            next = value
                .get("links")
                .and_then(|l| l.get("next"))
                .and_then(Json::as_str)
                .map(|s| s.strip_prefix(self.base()).unwrap_or(s).to_owned())
                .filter(|s| !s.is_empty());
            if next.is_none() {
                return Ok(items);
            }
        }
    }

    // ---- certificates ----

    pub async fn certificates(&self) -> Result<Vec<AscCertificate>> {
        self.certificates_of_type("IOS_DEVELOPMENT").await
    }

    pub async fn certificates_of_type(&self, kind: &str) -> Result<Vec<AscCertificate>> {
        let items = self
            .paginate("/v1/certificates", &[("filter[certificateType]", kind)])
            .await?;
        Ok(items.iter().map(certificate_of).collect())
    }

    /// Create an iOS development certificate from a CSR; returns it with DER.
    pub async fn create_certificate(&self, csr_pem: &str) -> Result<AscCertificate> {
        self.reject_write("create a certificate")?;
        let body = json!({
            "data": {
                "type": "certificates",
                "attributes": {
                    "csrContent": csr_pem,
                    "certificateType": "IOS_DEVELOPMENT",
                }
            }
        });
        let value = self
            .request("POST", "/v1/certificates", &[], Some(body))
            .await?;
        Ok(certificate_of(value.get("data").unwrap_or(&Json::Null)))
    }

    pub async fn revoke_certificate(&self, id: &str) -> Result<()> {
        self.reject_write("revoke a certificate")?;
        self.request("DELETE", &format!("/v1/certificates/{id}"), &[], None)
            .await?;
        Ok(())
    }

    // ---- devices ----

    pub async fn devices(&self) -> Result<Vec<AscDevice>> {
        let items = self
            .paginate("/v1/devices", &[("filter[platform]", "IOS")])
            .await?;
        Ok(items.iter().map(device_of).collect())
    }

    pub async fn register_device(&self, name: &str, udid: &str) -> Result<AscDevice> {
        self.reject_write("register a device")?;
        let body = json!({
            "data": {
                "type": "devices",
                "attributes": { "name": name, "platform": "IOS", "deviceIdentifier": udid }
            }
        });
        let value = self.request("POST", "/v1/devices", &[], Some(body)).await?;
        Ok(device_of(value.get("data").unwrap_or(&Json::Null)))
    }

    // ---- bundle identifiers ----

    pub async fn bundle_ids(&self) -> Result<Vec<AscBundleId>> {
        let items = self
            .paginate("/v1/bundleIds", &[("filter[platform]", "IOS")])
            .await?;
        Ok(items.iter().map(bundle_id_of).collect())
    }

    pub async fn create_bundle_id(&self, name: &str, bundle_id: &str) -> Result<AscBundleId> {
        self.reject_write("create a bundle identifier")?;
        let body = json!({
            "data": {
                "type": "bundleIds",
                "attributes": {
                    "name": name,
                    "bundleId": bundle_id,
                    "platform": "IOS",
                    // Xcode uses an explicit SKU so the id is reproducible.
                    "bundleIdSku": uuid::Uuid::new_v4().to_string(),
                }
            }
        });
        let value = self
            .request("POST", "/v1/bundleIds", &[], Some(body))
            .await?;
        Ok(bundle_id_of(value.get("data").unwrap_or(&Json::Null)))
    }

    // ---- capabilities ----

    /// The capabilities registered on an App ID.
    pub async fn capabilities(&self, bundle_id_id: &str) -> Result<Vec<AscCapability>> {
        let items = self
            .paginate(&format!("/v1/bundleIds/{bundle_id_id}/capabilities"), &[])
            .await?;
        Ok(items.iter().map(capability_of).collect())
    }

    /// Enable a capability on an App ID.
    ///
    /// Upstream's client also links the `capabilities` relationship, which the
    /// legacy ds2 endpoint requires and the public API forbids. Our session mode
    /// answers reads only, so this request is never sent there and the link is
    /// never needed.
    pub async fn create_capability(
        &self,
        bundle_id_id: &str,
        capability_type: &str,
        settings: &[CapabilitySetting],
    ) -> Result<()> {
        self.reject_write("register a capability")?;
        let body = json!({
            "data": {
                "type": "bundleIdCapabilities",
                "attributes": {
                    "capabilityType": capability_type,
                    "settings": settings_json(settings),
                },
                "relationships": {
                    "bundleId": { "data": { "type": "bundleIds", "id": bundle_id_id } },
                }
            }
        });
        self.request("POST", "/v1/bundleIdCapabilities", &[], Some(body))
            .await?;
        Ok(())
    }

    /// Replace a capability's settings.
    pub async fn update_capability(
        &self,
        id: &str,
        capability_type: &str,
        settings: &[CapabilitySetting],
    ) -> Result<()> {
        self.reject_write("change a capability")?;
        let body = json!({
            "data": {
                "type": "bundleIdCapabilities",
                "id": id,
                "attributes": {
                    "capabilityType": capability_type,
                    "settings": settings_json(settings),
                }
            }
        });
        self.request(
            "PATCH",
            &format!("/v1/bundleIdCapabilities/{id}"),
            &[],
            Some(body),
        )
        .await?;
        Ok(())
    }

    /// Remove a capability from an App ID.
    pub async fn delete_capability(&self, id: &str) -> Result<()> {
        self.reject_write("remove a capability")?;
        self.request(
            "DELETE",
            &format!("/v1/bundleIdCapabilities/{id}"),
            &[],
            None,
        )
        .await?;
        Ok(())
    }

    // ---- profiles ----

    pub async fn profiles(&self) -> Result<Vec<AscProfile>> {
        let items = self
            .paginate(
                "/v1/profiles",
                &[
                    ("filter[profileType]", "IOS_APP_DEVELOPMENT"),
                    ("include", "bundleId"),
                ],
            )
            .await?;
        let mut out = Vec::new();
        for item in &items {
            let mut profile = profile_of(item);
            profile.bundle_id = item
                .get("relationships")
                .and_then(|r| r.get("bundleId"))
                .and_then(|b| b.get("data"))
                .and_then(Json::as_object)
                .and_then(|d| d.get("id"))
                .and_then(Json::as_str)
                .map(str::to_owned);
            out.push(profile);
        }
        Ok(out)
    }

    /// Download a profile's `.mobileprovision` bytes.
    pub async fn profile(&self, id: &str) -> Result<Mobileprovision> {
        let value = self
            .request("GET", &format!("/v1/profiles/{id}"), &[], None)
            .await?;
        let der = profile_der(&value)?;
        Mobileprovision::from_der(&der)
    }

    /// Drop a profile. Replaced profiles accumulate on free teams, which have a
    /// small quota, so provisioning deletes the one it is superseding.
    pub async fn delete_profile(&self, id: &str) -> Result<()> {
        self.reject_write("delete a provisioning profile")?;
        self.request("DELETE", &format!("/v1/profiles/{id}"), &[], None)
            .await?;
        Ok(())
    }

    pub async fn create_profile(
        &self,
        name: &str,
        bundle_id_id: &str,
        certificate_ids: &[&str],
        device_ids: &[&str],
    ) -> Result<AscProfile> {
        self.reject_write("create a provisioning profile")?;
        let certificates: Vec<Json> = certificate_ids
            .iter()
            .map(|id| json!({ "type": "certificates", "id": id }))
            .collect();
        let devices: Vec<Json> = device_ids
            .iter()
            .map(|id| json!({ "type": "devices", "id": id }))
            .collect();
        let body = json!({
            "data": {
                "type": "profiles",
                "attributes": {
                    "name": name,
                    "profileType": "IOS_APP_DEVELOPMENT",
                    "platform": "IOS",
                },
                "relationships": {
                    "bundleId": { "data": { "type": "bundleIds", "id": bundle_id_id } },
                    "certificates": { "data": certificates },
                    "devices": { "data": devices },
                }
            }
        });
        let value = self
            .request("POST", "/v1/profiles", &[], Some(body))
            .await?;
        let mut profile = profile_of(value.get("data").unwrap_or(&Json::Null));
        profile.der = profile_der(&value).ok();
        Ok(profile)
    }
}

fn string(item: &Json, key: &str) -> String {
    item.get("attributes")
        .and_then(|a| a.get(key))
        .and_then(Json::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn id(item: &Json) -> String {
    item.get("id")
        .and_then(Json::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn der_field(item: &Json, key: &str) -> Option<Vec<u8>> {
    let text = item
        .get("attributes")
        .and_then(|a| a.get(key))
        .and_then(Json::as_str)?;
    base64::engine::general_purpose::STANDARD.decode(text).ok()
}

fn certificate_of(item: &Json) -> AscCertificate {
    AscCertificate {
        id: id(item),
        serial_number: string(item, "serialNumber"),
        name: string(item, "name"),
        certificate_type: string(item, "certificateType"),
        expiration_date: string(item, "expirationDate"),
        der: der_field(item, "certificateContent"),
    }
}

fn device_of(item: &Json) -> AscDevice {
    AscDevice {
        id: id(item),
        udid: string(item, "deviceIdentifier"),
        name: string(item, "name"),
        status: string(item, "status"),
    }
}

fn bundle_id_of(item: &Json) -> AscBundleId {
    AscBundleId {
        id: id(item),
        bundle_id: string(item, "identifier"),
        name: string(item, "name"),
        platform: string(item, "platform"),
    }
}

fn capability_of(item: &Json) -> AscCapability {
    AscCapability {
        id: id(item),
        capability_type: string(item, "capabilityType"),
        settings: item
            .get("attributes")
            .and_then(|a| a.get("settings"))
            .and_then(Json::as_array)
            .map(|items| items.iter().filter_map(setting_of).collect())
            .unwrap_or_default(),
    }
}

/// A setting as the portal describes it: only the keys are kept, the rest is
/// display text.
fn setting_of(item: &Json) -> Option<CapabilitySetting> {
    let key = item.get("key").and_then(Json::as_str)?.to_owned();
    let options = item
        .get("options")
        .and_then(Json::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|option| option.get("key").and_then(Json::as_str))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    Some(CapabilitySetting { key, options })
}

/// Settings as the API takes them.
fn settings_json(settings: &[CapabilitySetting]) -> Json {
    settings
        .iter()
        .map(|setting| {
            json!({
                "key": setting.key,
                "options": setting
                    .options
                    .iter()
                    .map(|option| json!({ "key": option }))
                    .collect::<Vec<_>>(),
            })
        })
        .collect()
}

fn profile_of(item: &Json) -> AscProfile {
    AscProfile {
        id: id(item),
        name: string(item, "name"),
        profile_type: string(item, "profileType"),
        expiration_date: string(item, "expirationDate"),
        bundle_id: None,
        der: der_field(item, "profileContent"),
    }
}

fn profile_der(value: &Json) -> Result<Vec<u8>> {
    let item = value.get("data").unwrap_or(&Json::Null);
    der_field(item, "profileContent").ok_or_else(|| Error::msg("profile response has no content"))
}
