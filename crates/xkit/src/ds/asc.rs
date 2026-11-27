//! App Store Connect: certificates, devices, bundle identifiers, profiles.
//!
//! In API-key mode this is a plain OpenAPI client against
//! `api.appstoreconnect.apple.com`. In Xcode-session mode it speaks the same
//! resource paths to the legacy `developerservices2.apple.com` endpoint, over
//! the protocol Xcode's own tooling uses: the base is `/services` (no `QH65B2`
//! prefix), `GET` and `DELETE` travel as `POST` with an `X-HTTP-Method-Override`
//! header and their query moved into the body, every request carries the team
//! id — in the query for reads, in `data.attributes` for writes — and the
//! session signs with Grand Slam plus anisette headers. This is the shape
//! upstream's `DeveloperAPIXcodeAuthMiddleware` implements, field names and all.

use base64::Engine as _;
use serde_json::{json, Value as Json};

use crate::gs::anisette::{AnisetteData, XCODE_APP_INFO, XCODE_VERSION, XCODE_VERSION_KEY};
use crate::model::Mobileprovision;
use crate::{Error, Result};

use super::jwt::{JwtSigner, AUDIENCE, DEFAULT_TTL};
use super::AuthToken;

const ASC_BASE: &str = "https://api.appstoreconnect.apple.com";
/// Upstream's base for a session: the ASC paths hang off `/services`, not off
/// the `QH65B2` path the legacy action API uses.
const SESSION_BASE: &str = "https://developerservices2.apple.com/services";

/// Device classes that run iOS apps. The session endpoint lists every platform,
/// so the filter is local — upstream's `supportsIOSApps` test.
const IOS_CLASSES: [&str; 3] = ["IPAD", "IPHONE", "IPOD"];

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
    /// `IPHONE`, `IPAD`, `MAC`, ...
    pub device_class: String,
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
        team_id: Option<String>,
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
                team_id,
                ..
            } => Mode::Session {
                token: session.clone(),
                adsid: adsid.clone(),
                team_id: team_id.clone(),
            },
        };
        Ok(Self {
            http: reqwest::Client::new(),
            mode,
        })
    }

    /// True for a Grand Slam session, whose portal is the legacy endpoint.
    pub fn is_session(&self) -> bool {
        matches!(self.mode, Mode::Session { .. })
    }

    /// The session's headers, one set per request: the anisette password rotates
    /// every half minute, so it is minted fresh. `override_method` is the HTTP
    /// verb the tunnel carries, present only for GET and DELETE.
    async fn headers_for(&self, override_method: Option<&str>) -> Result<Vec<(String, String)>> {
        match &self.mode {
            Mode::Key { signer } => Ok(vec![(
                "Authorization".to_owned(),
                format!("Bearer {}", signer.token(AUDIENCE, DEFAULT_TTL)?),
            )]),
            Mode::Session {
                token,
                adsid,
                team_id: _,
            } => {
                let anisette = AnisetteData::fetch(&self.http).await?;
                let mut headers = vec![
                    ("Accept".to_owned(), "application/vnd.api+json".to_owned()),
                    (
                        reqwest::header::CONTENT_TYPE.as_str().to_owned(),
                        "application/vnd.api+json".to_owned(),
                    ),
                    ("Accept-Encoding".to_owned(), "gzip, deflate".to_owned()),
                    ("User-Agent".to_owned(), "Xcode".to_owned()),
                    (XCODE_VERSION_KEY.to_owned(), XCODE_VERSION.to_owned()),
                    ("X-Apple-App-Info".to_owned(), XCODE_APP_INFO.to_owned()),
                    ("X-Apple-I-Identity-Id".to_owned(), adsid.clone()),
                    ("X-Apple-GS-Token".to_owned(), token.clone()),
                ];
                headers.extend(anisette.dictionary());
                if let Some(method) = override_method {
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

    /// One request; returns the response `data`.
    async fn request(
        &self,
        method: &str,
        path: &str,
        query: &[(&str, &str)],
        body: Option<Json>,
    ) -> Result<Json> {
        let query_string = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(query.iter().map(|(k, v)| (*k, *v)))
            .finish();
        self.send(method, path, &query_string, body).await
    }

    /// As [`request`], with an already-encoded query — pagination cursors arrive
    /// as ready-made query strings.
    async fn send(
        &self,
        method: &str,
        path: &str,
        query: &str,
        body: Option<Json>,
    ) -> Result<Json> {
        let url = format!("{}{}", self.base(), path);
        let requested = method;
        let (method, override_method, body) = match &self.mode {
            Mode::Key { .. } => (method.to_owned(), None, body),
            Mode::Session { team_id, .. } => {
                let team_id = team_id.as_deref().ok_or_else(|| {
                    Error::msg(
                        "the developer portal needs a team for this request; run \
                         `xtool auth login` to pick one",
                    )
                })?;
                ds2_shape(method, query, body, team_id)?
            }
        };
        // A session carries its query in the body; the API key puts it in the URL.
        let full = if query.is_empty() || self.is_session() {
            url.clone()
        } else {
            format!("{url}?{query}")
        };
        let mut builder = self.http.request(
            reqwest::Method::from_bytes(method.as_bytes())
                .map_err(|e| Error::msg(format!("invalid HTTP method: {e}")))?,
            &full,
        );
        for (key, value) in self.headers_for(override_method.as_deref()).await? {
            builder = builder.header(key, value);
        }
        if let Some(body) = body {
            builder = builder.json(&body);
        }
        let response = builder.send().await?;
        let status = response.status();
        let encoding = response
            .headers()
            .get(reqwest::header::CONTENT_ENCODING)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        let bytes = super::decode_response_body(&encoding, &response.bytes().await?)?;
        let text = String::from_utf8(bytes)
            .map_err(|_| Error::msg("developer services returned invalid UTF-8"))?;
        if !status.is_success() {
            return Err(Error::Api {
                status: status.as_u16(),
                url,
                body: text,
            });
        }
        let value = success_body(requested, &text)?;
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
                    // The link is `path?query`, absolute or relative to the base.
                    let link = cursor.strip_prefix(self.base()).unwrap_or(cursor);
                    let (path, query) = match link.split_once('?') {
                        Some((path, query)) => (path, query),
                        None => (link, ""),
                    };
                    self.send("GET", path, query, None).await?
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
                .map(str::to_owned)
                .filter(|s| !s.is_empty());
            if next.is_none() {
                return Ok(items);
            }
        }
    }

    // ---- certificates ----

    /// Every certificate on the portal. Listed unfiltered, as upstream does: a
    /// personal team's certificate replacement sweeps the whole set.
    pub async fn certificates(&self) -> Result<Vec<AscCertificate>> {
        let items = self.paginate("/v1/certificates", &[]).await?;
        Ok(items.iter().map(certificate_of).collect())
    }

    pub async fn certificates_of_type(&self, kind: &str) -> Result<Vec<AscCertificate>> {
        let items = self
            .paginate("/v1/certificates", &[("filter[certificateType]", kind)])
            .await?;
        Ok(items.iter().map(certificate_of).collect())
    }

    /// Create an iOS development certificate from a CSR; returns it with DER.
    pub async fn create_certificate(&self, csr_pem: &str) -> Result<AscCertificate> {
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
        self.request("DELETE", &format!("/v1/certificates/{id}"), &[], None)
            .await?;
        Ok(())
    }

    // ---- devices ----

    /// The devices that run iOS apps, every platform's records filtered locally
    /// the way upstream filters `deviceClass`.
    pub async fn devices(&self) -> Result<Vec<AscDevice>> {
        let items = self.paginate("/v1/devices", &[]).await?;
        Ok(items
            .iter()
            .map(device_of)
            .filter(|device| IOS_CLASSES.contains(&device.device_class.as_str()))
            .collect())
    }

    pub async fn register_device(&self, name: &str, udid: &str) -> Result<AscDevice> {
        let attributes = match &self.mode {
            // The session endpoint's schema names the identifier `udid`; the
            // public API renamed it to `deviceIdentifier`.
            Mode::Session { .. } => json!({ "name": name, "platform": "IOS", "udid": udid }),
            Mode::Key { .. } => {
                json!({ "name": name, "platform": "IOS", "deviceIdentifier": udid })
            }
        };
        let body = json!({ "data": { "type": "devices", "attributes": attributes } });
        let value = self.request("POST", "/v1/devices", &[], Some(body)).await?;
        Ok(device_of(value.get("data").unwrap_or(&Json::Null)))
    }

    // ---- bundle identifiers ----

    pub async fn bundle_ids(&self) -> Result<Vec<AscBundleId>> {
        let items = self.paginate("/v1/bundleIds", &[]).await?;
        Ok(items.iter().map(bundle_id_of).collect())
    }

    pub async fn create_bundle_id(&self, name: &str, bundle_id: &str) -> Result<AscBundleId> {
        let attributes = match &self.mode {
            // The session endpoint takes the id under `identifier`, and knows
            // no SKU; the public API renamed the field to `bundleId`.
            Mode::Session { .. } => {
                json!({ "name": name, "platform": "IOS", "identifier": bundle_id })
            }
            Mode::Key { .. } => json!({
                "name": name,
                "platform": "IOS",
                "bundleId": bundle_id,
                // Xcode uses an explicit SKU so the id is reproducible.
                "bundleIdSku": uuid::Uuid::new_v4().to_string(),
            }),
        };
        let body = json!({ "data": { "type": "bundleIds", "attributes": attributes } });
        let value = self
            .request("POST", "/v1/bundleIds", &[], Some(body))
            .await?;
        Ok(bundle_id_of(value.get("data").unwrap_or(&Json::Null)))
    }

    // ---- capabilities ----

    /// The capabilities registered on an App ID.
    pub async fn capabilities(&self, bundle_id_id: &str) -> Result<Vec<AscCapability>> {
        let items = self
            .paginate(
                &format!("/v1/bundleIds/{bundle_id_id}/bundleIdCapabilities"),
                &[],
            )
            .await?;
        Ok(items.iter().map(capability_of).collect())
    }

    /// Enable a capability on an App ID. The legacy endpoint additionally
    /// requires the `capabilities` relationship, which the public API rejects —
    /// upstream sends it "iff using ds2 API", so the mode decides.
    pub async fn create_capability(
        &self,
        bundle_id_id: &str,
        capability_type: &str,
        settings: &[CapabilitySetting],
    ) -> Result<()> {
        let mut relationships = json!({
            "bundleId": { "data": { "type": "bundleIds", "id": bundle_id_id } },
        });
        if self.is_session() {
            relationships["capability"] =
                json!({ "data": { "type": "capabilities", "id": capability_type } });
        }
        let body = json!({
            "data": {
                "type": "bundleIdCapabilities",
                "attributes": {
                    "capabilityType": capability_type,
                    "settings": settings_json(settings),
                },
                "relationships": relationships,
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

    /// The profiles attached to an App ID, read the way upstream reads them: the
    /// bundle-id record includes them. `filter[identifier]` is a prefix filter,
    /// so the match is checked for equality.
    pub async fn profiles_of_bundle_id(&self, bundle_id: &str) -> Result<Vec<String>> {
        let items = self
            .paginate(
                "/v1/bundleIds",
                &[
                    ("filter[identifier]", bundle_id),
                    ("include", "profiles"),
                    ("fields[profiles]", "bundleId"),
                ],
            )
            .await?;
        Ok(items
            .iter()
            .filter(|item| string(item, "identifier") == bundle_id)
            .flat_map(|item| {
                item.get("relationships")
                    .and_then(|r| r.get("profiles"))
                    .and_then(|p| p.get("data"))
                    .and_then(Json::as_array)
                    .map(|data| {
                        data.iter()
                            .filter_map(|entry| entry.get("id").and_then(Json::as_str))
                            .map(str::to_owned)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default()
            })
            .collect())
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

/// A successful reply's body. A `DELETE` answers with none - and a session
/// sends its `DELETE` as a `POST`, so the verb asked for decides, not the
/// one sent.
fn success_body(requested: &str, text: &str) -> Result<Json> {
    if requested == "DELETE" && text.trim().is_empty() {
        return Ok(Json::Null);
    }
    serde_json::from_str(text)
        .map_err(|e| Error::msg(format!("developer services returned non-JSON: {e}\n{text}")))
}

/// The session endpoint's request shape — upstream's
/// `DeveloperAPIXcodeAuthMiddleware`: `GET` and `DELETE` are sent as `POST`
/// carrying an override header, with the team added to the query and the whole
/// query moved into the body; `POST` and `PATCH` keep their method and carry the
/// team inside `data.attributes`. Returns the method to send, the override
/// header's value, and the body.
fn ds2_shape(
    method: &str,
    query: &str,
    body: Option<Json>,
    team_id: &str,
) -> Result<(String, Option<String>, Option<Json>)> {
    match method {
        "GET" | "DELETE" => Ok((
            "POST".to_owned(),
            Some(method.to_owned()),
            Some(json!({ "urlEncodedQueryParams": merge_team(query, team_id) })),
        )),
        "POST" | "PATCH" => Ok((method.to_owned(), None, Some(with_team(body, team_id)))),
        other => Err(Error::msg(format!(
            "the developer portal does not tunnel {other} requests"
        ))),
    }
}

/// `query` with `teamId` set, replacing any that is already there.
fn merge_team(query: &str, team_id: &str) -> String {
    let team = format!("teamId={team_id}");
    let kept: Vec<&str> = query
        .split('&')
        .filter(|part| !part.is_empty() && *part != "teamId" && !part.starts_with("teamId="))
        .collect();
    if kept.is_empty() {
        team
    } else {
        format!("{}&{team}", kept.join("&"))
    }
}

/// The write body with `data.attributes.teamId` set, as upstream injects it.
fn with_team(body: Option<Json>, team_id: &str) -> Json {
    let mut body = body.unwrap_or_else(|| json!({}));
    body["data"]["attributes"]["teamId"] = json!(team_id);
    body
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
        udid: {
            let attributes = item.get("attributes");
            attributes
                .and_then(|a| a.get("udid"))
                // The public API renamed ds2's `udid`.
                .or_else(|| attributes.and_then(|a| a.get("deviceIdentifier")))
                .and_then(Json::as_str)
                .unwrap_or_default()
                .to_owned()
        },
        name: string(item, "name"),
        status: string(item, "status"),
        device_class: string(item, "deviceClass"),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_read_travels_as_a_post_with_the_query_in_the_body() {
        let (method, override_method, body) = ds2_shape(
            "GET",
            "filter%5Bidentifier%5D=com.example",
            None,
            "TEAM1234",
        )
        .unwrap();
        assert_eq!(method, "POST", "the tunnel's verb is always POST");
        assert_eq!(override_method.as_deref(), Some("GET"));
        assert_eq!(
            body.unwrap(),
            json!({ "urlEncodedQueryParams": "filter%5Bidentifier%5D=com.example&teamId=TEAM1234" }),
            "the team rides along with the query"
        );
    }

    #[test]
    fn a_session_write_carries_the_team_in_its_attributes() {
        let body = json!({
            "data": {
                "type": "bundleIds",
                "attributes": { "name": "XTool com example Hello" },
            }
        });
        let (method, override_method, sent) =
            ds2_shape("POST", "", Some(body), "TEAM1234").unwrap();
        assert_eq!(method, "POST", "writes keep their verb");
        assert_eq!(override_method, None, "and take no override header");
        assert_eq!(
            sent.unwrap()["data"]["attributes"],
            json!({
                "name": "XTool com example Hello",
                "teamId": "TEAM1234",
            })
        );

        // A delete is a read's shape: the id is in the path, the query is empty.
        let (method, override_method, body) = ds2_shape("DELETE", "", None, "TEAM1234").unwrap();
        assert_eq!(method, "POST");
        assert_eq!(override_method.as_deref(), Some("DELETE"));
        assert_eq!(
            body.unwrap(),
            json!({ "urlEncodedQueryParams": "teamId=TEAM1234" })
        );
    }

    /// A session's delete travels as a `POST` and is answered with no body:
    /// that is the delete succeeding, not a reply xtool cannot read.
    #[test]
    fn a_tunnelled_delete_answered_with_nothing_succeeded() {
        let (sent, _, _) = ds2_shape("DELETE", "", None, "TEAM1234").unwrap();
        assert_eq!(sent, "POST");
        assert_eq!(success_body("DELETE", "").unwrap(), Json::Null);
        // Every other reply carries JSON.
        assert!(success_body("POST", "").is_err());
        assert_eq!(
            success_body("GET", r#"{"data":[]}"#).unwrap(),
            json!({ "data": [] })
        );
    }

    #[test]
    fn a_cursor_query_keeps_the_team_it_arrives_with() {
        // `links.next` carries its own teamId; a later page is the same session.
        assert_eq!(
            merge_team("filter%5Bplatform%5D=IOS&teamId=OLD&cursor=abc", "NEW"),
            "filter%5Bplatform%5D=IOS&cursor=abc&teamId=NEW"
        );
        assert_eq!(merge_team("", "NEW"), "teamId=NEW");
    }
}
