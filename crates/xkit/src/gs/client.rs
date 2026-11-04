//! The Grand Slam (Apple ID / GSA) request layer.
//!
//! Grand Slam is XML-plist RPC over HTTPS: every operation is a POST of
//! `{Header, Request: {o, u, cpd, …}}` to the `gsService` URL published by
//! `https://gsa.apple.com/grandslam/GsService2/lookup`, and every response is
//! `{Status: {ec, em}, Response: {…}}`. Endpoints and request shapes follow
//! upstream Xtool's `GrandSlamClient.swift`.

use std::sync::Mutex;

use plist::{Dictionary, Value};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};

use crate::plistx::{self, DictExt};
use crate::{Error, Result};

use super::anisette::{AnisetteData, DeviceInfo, XCODE_APP_INFO, XCODE_VERSION, XCODE_VERSION_KEY};
use super::LoginData;

const LOOKUP_URL: &str = "https://gsa.apple.com/grandslam/GsService2/lookup";

/// The content type of a Grand Slam plist. Apple's edge answers the older
/// `text/x-xml-plist` with a bare 403 since October 2026 (blog.illixion.com
/// -80046 post-mortem; upstream xtool sends what its plist encoder types:
/// `text/xml` for operations, `application/x-plist` for the 2FA endpoints).
const GSA_CONTENT_TYPE: &str = "text/xml";

/// The service URLs the Grand Slam lookup publishes. The client caches these
/// per process; the built-in anisette provider calls this one directly.
pub async fn lookup_endpoints(http: &reqwest::Client) -> Result<Endpoints> {
    let device = DeviceInfo::load()?;
    lookup_for_device(http, &device).await
}

async fn lookup_for_device(http: &reqwest::Client, device: &DeviceInfo) -> Result<Endpoints> {
    let mut request = http
        .get(LOOKUP_URL)
        .header(reqwest::header::USER_AGENT, &device.user_agent);
    let mut identity = device.dictionary();
    // The Android URL bag omits the desktop auth routes. Discovery uses a
    // desktop profile; operations still use the provider's actual profile.
    if device.client_info.contains("<Android;") {
        identity[0].1 =
            "<MacBookPro13,2> <macOS;13.1;22C65> <com.apple.AuthKit/1 (com.apple.akd/1.0)>"
                .to_owned();
    }
    for (key, value) in identity.into_iter().chain([
        ("X-Apple-I-Locale".to_owned(), "en_US".to_owned()),
        ("X-Apple-I-TimeZone".to_owned(), "UTC".to_owned()),
        ("X-Apple-I-TimeZone-Offset".to_owned(), "0".to_owned()),
        ("X-MMe-Country".to_owned(), "US".to_owned()),
    ]) {
        request = request.header(header_name(&key)?, value);
    }
    let body = request.send().await?.error_for_status()?.bytes().await?;
    let value = plistx::decode(&body)?;
    let urls = value
        .as_dictionary()
        .and_then(|d| d.dict("urls"))
        .ok_or_else(|| Error::msg("endpoint lookup returned no `urls` dictionary"))?;
    Ok(Endpoints {
        gs_service: string(urls, "gsService")?,
        secondary_auth: string(urls, "secondaryAuth")?,
        trusted_device_secondary_auth: string(urls, "trustedDeviceSecondaryAuth")?,
        validate_code: string(urls, "validateCode")?,
        mid_start_provisioning: string(urls, "midStartProvisioning")?,
        mid_finish_provisioning: string(urls, "midFinishProvisioning")?,
    })
}

#[derive(Debug, Clone)]
pub struct Endpoints {
    pub gs_service: String,
    pub secondary_auth: String,
    pub trusted_device_secondary_auth: String,
    pub validate_code: String,
    pub mid_start_provisioning: String,
    pub mid_finish_provisioning: String,
}

pub struct GrandSlamClient {
    http: reqwest::Client,
    device: DeviceInfo,
    endpoints: Mutex<Option<Endpoints>>,
    sms_cookies: Mutex<std::collections::BTreeMap<String, String>>,
}

impl GrandSlamClient {
    pub fn new() -> Result<Self> {
        Ok(Self {
            // GSA dislikes reused keep-alive connections.
            http: crate::tls::apple()?.pool_max_idle_per_host(0).build()?,
            device: DeviceInfo::load()?,
            endpoints: Mutex::new(None),
            sms_cookies: Mutex::new(std::collections::BTreeMap::new()),
        })
    }

    pub fn http(&self) -> &reqwest::Client {
        &self.http
    }

    pub fn device(&self) -> &DeviceInfo {
        &self.device
    }

    /// Service URLs, fetched once per process.
    pub async fn endpoints(&self) -> Result<Endpoints> {
        if let Some(endpoints) = self.endpoints.lock().unwrap().clone() {
            return Ok(endpoints);
        }
        let anisette = AnisetteData::fetch(&self.http).await?;
        let endpoints = lookup_for_device(&self.http, &anisette.device).await?;
        *self.endpoints.lock().unwrap() = Some(endpoints.clone());
        Ok(endpoints)
    }

    fn headers(&self, anisette: &AnisetteData, extra: Vec<(String, String)>) -> Result<HeaderMap> {
        let mut headers = HeaderMap::new();
        headers.insert(reqwest::header::ACCEPT, HeaderValue::from_static("*/*"));
        headers.insert(
            reqwest::header::CONTENT_TYPE,
            HeaderValue::from_static(GSA_CONTENT_TYPE),
        );
        headers.insert(
            reqwest::header::USER_AGENT,
            header_value(&anisette.device.user_agent)?,
        );
        for (key, value) in anisette.dictionary() {
            headers.insert(header_name(&key)?, header_value(&value)?);
        }
        for (key, value) in extra {
            headers.insert(header_name(&key)?, header_value(&value)?);
        }
        Ok(headers)
    }

    /// One `gsService` operation. Returns the `Response` dictionary.
    pub async fn operation(
        &self,
        operation: &str,
        username: &str,
        parameters: Dictionary,
    ) -> Result<Dictionary> {
        let anisette = AnisetteData::fetch(self.http()).await?;
        let url = self.endpoints().await?.gs_service;

        let mut cpd = Dictionary::new();
        for (key, value) in [
            ("bootstrap", Value::from(true)),
            ("icscrec", Value::from(true)),
            ("pbe", Value::from(false)),
            ("prkgen", Value::from(true)),
            ("svct", Value::from("iCloud")),
            ("loc", Value::from("en_US")),
        ] {
            cpd.insert(key.to_owned(), value);
        }
        for (key, value) in anisette.dictionary() {
            cpd.insert(key, Value::from(value));
        }

        let mut request = Dictionary::new();
        request.insert("o".to_owned(), Value::from(operation));
        request.insert("u".to_owned(), Value::from(username));
        request.insert("cpd".to_owned(), Value::Dictionary(cpd));
        for (key, value) in parameters {
            request.insert(key, value);
        }
        let body = plistx::dict_with(|d| {
            d.insert(
                "Header".to_owned(),
                plistx::dict_with(|h| {
                    h.insert("Version".to_owned(), Value::from("1.0.1"));
                }),
            );
            d.insert("Request".to_owned(), Value::Dictionary(request));
        });

        let response = self
            .http
            .post(&url)
            .headers(self.headers(&anisette, vec![])?)
            .body(plistx::encode_xml(&body)?)
            .send()
            .await?;
        let status = response.status();
        let bytes = response.bytes().await?;
        tracing::debug!(operation, %status, "Grand Slam response");
        if !status.is_success() {
            return Err(Error::Api {
                status: status.as_u16(),
                url,
                body: String::from_utf8_lossy(&bytes).into_owned(),
            });
        }

        let value = plistx::expect_dict(plistx::decode(&bytes)?)?;
        check_status(&value)?;
        envelope_dict(&value, "Response").ok_or_else(|| {
            Error::msg(format!(
                "{operation}: response has no `Response` dictionary"
            ))
        })
    }

    /// A 2FA request (trusted device, SMS, code validation). Success is a bare
    /// HTTP 200; the body is buddyml and not parsed.
    async fn two_factor(
        &self,
        method: reqwest::Method,
        url: &str,
        login: &LoginData,
        body: Option<Dictionary>,
        extra: Vec<(String, String)>,
    ) -> Result<()> {
        let anisette = AnisetteData::fetch(self.http()).await?;
        let mut headers = vec![
            ("Accept".to_owned(), "application/x-buddyml".to_owned()),
            // The 2FA endpoints are plain-plist RPC; measured reports types
            // their body `application/x-plist`.
            ("Content-Type".to_owned(), "application/x-plist".to_owned()),
            ("X-Apple-App-Info".to_owned(), XCODE_APP_INFO.to_owned()),
            (XCODE_VERSION_KEY.to_owned(), XCODE_VERSION.to_owned()),
            ("X-Apple-Identity-Token".to_owned(), login.identity_token()),
        ];
        headers.extend(extra);
        let mut builder = self
            .http
            .request(method, url)
            .headers(self.headers(&anisette, headers)?);
        if let Some(body) = body {
            builder = builder.body(plistx::encode_xml(&Value::Dictionary(body))?);
        }
        let response = builder.send().await?;
        let status = response.status();
        if status.is_success() {
            return Ok(());
        }
        let body = response.text().await.unwrap_or_default();
        Err(Error::Api {
            status: status.as_u16(),
            url: url.to_owned(),
            body,
        })
    }

    pub async fn get_two_factor(
        &self,
        url: &str,
        login: &LoginData,
        extra: Vec<(String, String)>,
    ) -> Result<()> {
        self.two_factor(reqwest::Method::GET, url, login, None, extra)
            .await
    }

    pub async fn post_two_factor(
        &self,
        url: &str,
        login: &LoginData,
        body: Dictionary,
        extra: Vec<(String, String)>,
    ) -> Result<()> {
        self.two_factor(reqwest::Method::POST, url, login, Some(body), extra)
            .await
    }

    /// Apple's current SMS API uses JSON, numeric phone IDs and session
    /// cookies from the `/auth` page. Keep those cookies inside this client.
    pub(crate) async fn sms_request(
        &self,
        method: reqwest::Method,
        url: &str,
        login: &LoginData,
        body: Option<serde_json::Value>,
    ) -> Result<String> {
        let anisette = AnisetteData::fetch(self.http()).await?;
        let mut extra = vec![
            ("Content-Type".to_owned(), "application/json".to_owned()),
            (
                "Accept".to_owned(),
                if body.is_some() {
                    "application/json"
                } else {
                    "text/html"
                }
                .to_owned(),
            ),
            ("Accept-Language".to_owned(), "en-us".to_owned()),
            ("X-Apple-Identity-Token".to_owned(), login.identity_token()),
            ("X-Apple-App-Info".to_owned(), XCODE_APP_INFO.to_owned()),
            (XCODE_VERSION_KEY.to_owned(), XCODE_VERSION.to_owned()),
        ];
        let cookies = self
            .sms_cookies
            .lock()
            .unwrap()
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("; ");
        if !cookies.is_empty() {
            extra.push(("Cookie".to_owned(), cookies));
        }
        let mut request = self
            .http
            .request(method, url)
            .headers(self.headers(&anisette, extra)?);
        if let Some(body) = &body {
            request = request.json(body);
        }
        let response = request.send().await?;
        for cookie in response.headers().get_all(reqwest::header::SET_COOKIE) {
            if let Ok(cookie) = cookie.to_str() {
                if let Some((name, value)) =
                    cookie.split(';').next().and_then(|s| s.split_once('='))
                {
                    self.sms_cookies
                        .lock()
                        .unwrap()
                        .insert(name.trim().to_owned(), value.to_owned());
                }
            }
        }
        let status = response.status();
        let text = response.text().await?;
        decode_sms_response(status.as_u16(), url, text, body.is_some())
    }
}

fn decode_sms_response(status: u16, url: &str, text: String, expect_json: bool) -> Result<String> {
    let json = serde_json::from_str::<serde_json::Value>(&text).ok();
    let message = json
        .as_ref()
        .and_then(|json| json.get("serviceErrors"))
        .and_then(|v| v.as_array())
        .filter(|v| !v.is_empty())
        .map(|errors| {
            errors
                .iter()
                .filter_map(|e| e.get("message").and_then(|v| v.as_str()))
                .collect::<Vec<_>>()
                .join("; ")
        });
    if !(200..300).contains(&status) {
        return Err(Error::Api {
            status,
            url: url.to_owned(),
            body: message
                .unwrap_or_else(|| "Apple refused the SMS verification request".to_owned()),
        });
    }
    if let Some(message) = message {
        return Err(Error::msg(format!("Apple's SMS endpoint: {message}")));
    }
    if expect_json && !text.trim().is_empty() && !json.as_ref().is_some_and(|v| v.is_object()) {
        return Err(Error::msg(
            "Apple's SMS endpoint returned a page instead of a JSON result",
        ));
    }
    Ok(text)
}

impl Default for GrandSlamClient {
    fn default() -> Self {
        Self::new().expect("default client")
    }
}

fn header_name(key: &str) -> Result<HeaderName> {
    HeaderName::from_bytes(key.as_bytes())
        .map_err(|e| Error::msg(format!("invalid header name {key}: {e}")))
}

fn header_value(value: &str) -> Result<HeaderValue> {
    HeaderValue::from_str(value).map_err(|e| Error::msg(format!("invalid header value: {e}")))
}

/// The `Response` (or `Status`) sub-dictionary of a Grand Slam envelope.
fn envelope_dict(value: &Dictionary, key: &str) -> Option<Dictionary> {
    value.dict(key).cloned()
}

/// A Grand Slam envelope's `Status.ec`, the first thing every response is
/// checked against: `0` is success, anything else is Apple's own auth error.
pub(crate) fn check_status(value: &Dictionary) -> Result<()> {
    let empty = Dictionary::new();
    // Some answers carry the verdict inside `Response` and leave the top
    // level bare (measured: `init` answers HTTP 200 with
    // `Response.Status.ec = -80043` and no payload, which read only at the
    // top level hid the code behind "response has no `sp`").
    let response = value.dict("Response").unwrap_or(&empty);
    let status = value
        .dict("Status")
        .or_else(|| response.dict("Status"))
        .unwrap_or(&empty);
    let code = status.int("ec").unwrap_or(0);
    if code == 0 {
        return Ok(());
    }
    Err(Error::Auth {
        code,
        message: status.str("em").unwrap_or("unknown error").to_owned(),
    })
}

fn string(dict: &Dictionary, key: &str) -> Result<String> {
    dict.str(key)
        .map(str::to_owned)
        .ok_or_else(|| Error::msg(format!("endpoint lookup is missing `{key}`")))
}

/// The HTTP status of an [`Error::Api`], for flow control (403 = code denied).
pub fn api_status(error: &Error) -> Option<u16> {
    match error {
        Error::Api { status, .. } => Some(*status),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn sms_does_not_treat_a_successful_landing_page_or_json_error_as_delivery() {
        let url = "https://gsa.apple.com/auth/verify/phone";
        assert!(super::decode_sms_response(200, url, "<html>Sign in</html>".into(), true).is_err());
        let error = super::decode_sms_response(
            200,
            url,
            r#"{"serviceErrors":[{"message":"Could not send verification code"}]}"#.into(),
            true,
        )
        .unwrap_err();
        assert!(error
            .to_string()
            .contains("Could not send verification code"));
        assert!(super::decode_sms_response(200, url, r#"{"success":true}"#.into(), true).is_ok());
        assert!(super::decode_sms_response(204, url, String::new(), true).is_ok());
    }
    const SERVICE_URL: &str = "https://gsa.apple.com/grandslam/GsService2";

    /// The Grand Slam service, POSTed to as the repro does, status only.
    async fn service_status(http: &reqwest::Client, client_info: &str, user_agent: &str) -> u16 {
        let mut request = http
            .post(SERVICE_URL)
            .header("X-Mme-Device-Id", "C0F2AF31-5685-42A6-BECD-20A0CF7F6D7D")
            .header("X-MMe-Client-Info", client_info)
            .body("t");
        if !user_agent.is_empty() {
            request = request.header(reqwest::header::USER_AGENT, user_agent);
        }
        request
            .send()
            .await
            .expect("gsa.apple.com is not reachable")
            .status()
            .as_u16()
    }

    /// The rule Apple's edge runs on the Grand Slam service, measured live
    /// with this crate's own client. Client-info naming `com.apple.dt.Xcode`
    /// is refused with a 190-byte HTML 503 before anything is evaluated —
    /// the 503 that breaks every login reporting that identity (measured reports,
    /// #404; measured reports; measured reports) — while the akd identities reach
    /// the service and get the ordinary 401.
    ///
    /// Requests are paced: several unauthenticated POSTs a few seconds apart
    /// earn the whole IP a blanket 503 for a while — the throttle
    /// anisette servers tells clients to ride out with 5–15 s
    /// retries — which measures nothing. Needs network, takes two minutes.
    ///
    /// ```text
    /// cargo test --lib -- --ignored gsa_edge --nocapture
    /// ```
    #[tokio::test]
    #[ignore = "hits gsa.apple.com, ~2 minutes of pacing"]
    async fn gsa_edge_screens_the_client_info_header() {
        const XCODE_CLIENT_INFO: &str =
            "<Mac14,2> <macOS;15.7.5;24G624> <com.apple.AuthKit/1 (com.apple.dt.Xcode/3594.4.19)>";
        const MODERN_MAC_CLIENT_INFO: &str =
            "<Mac17,3> <macOS;27.0;26A5416b> <com.apple.AuthKit/1 (com.apple.akd/1.0)>";
        const AKD_USER_AGENT: &str = "akd/1.0 CFNetwork/808.1.4";
        let http = crate::tls::apple()
            .unwrap()
            .pool_max_idle_per_host(0)
            .build()
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        for (label, client_info, user_agent) in [
            ("Xcode client-info", XCODE_CLIENT_INFO, AKD_USER_AGENT),
            (
                "Android akd client-info (the built-in provider)",
                crate::gs::anisette::DEFAULT_CLIENT_INFO,
                crate::gs::anisette::DEFAULT_USER_AGENT,
            ),
            (
                "modern Mac akd client-info",
                MODERN_MAC_CLIENT_INFO,
                AKD_USER_AGENT,
            ),
        ] {
            println!(
                "{label}: {}",
                service_status(&http, client_info, user_agent).await
            );
            tokio::time::sleep(std::time::Duration::from_secs(20)).await;
        }
        let xcode = service_status(&http, XCODE_CLIENT_INFO, "").await;
        println!("Xcode client-info, no user agent: {xcode}");
        tokio::time::sleep(std::time::Duration::from_secs(20)).await;
        let akd = service_status(
            &http,
            crate::gs::anisette::DEFAULT_CLIENT_INFO,
            crate::gs::anisette::DEFAULT_USER_AGENT,
        )
        .await;
        println!("akd client-info, akd user agent: {akd}");
        assert_eq!(
            xcode, 503,
            "client-info naming Xcode must be refused at the edge"
        );
        assert_eq!(
            akd, 401,
            "the identity the provider reports must reach the service"
        );
    }
}
