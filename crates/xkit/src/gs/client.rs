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

/// The service URLs the Grand Slam lookup publishes. The client caches these
/// per process; the built-in anisette provider calls this one directly.
pub async fn lookup_endpoints(http: &reqwest::Client) -> Result<Endpoints> {
    let device = DeviceInfo::load()?;
    let mut request = http
        .get(LOOKUP_URL)
        .header(reqwest::header::USER_AGENT, &device.user_agent);
    for (key, value) in device.dictionary().into_iter().chain([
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
}

impl GrandSlamClient {
    pub fn new() -> Result<Self> {
        Ok(Self {
            // GSA dislikes reused keep-alive connections.
            http: crate::tls::apple()?.pool_max_idle_per_host(0).build()?,
            device: DeviceInfo::load()?,
            endpoints: Mutex::new(None),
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
        let endpoints = lookup_endpoints(&self.http).await?;
        *self.endpoints.lock().unwrap() = Some(endpoints.clone());
        Ok(endpoints)
    }

    fn headers(
        &self,
        anisette: &AnisetteData,
        mut extra: Vec<(String, String)>,
    ) -> Result<HeaderMap> {
        let mut headers = HeaderMap::new();
        headers.insert(reqwest::header::ACCEPT, HeaderValue::from_static("*/*"));
        headers.insert(
            reqwest::header::CONTENT_TYPE,
            HeaderValue::from_static("text/x-xml-plist"),
        );
        headers.insert(
            reqwest::header::USER_AGENT,
            header_value(&anisette.device.user_agent)?,
        );
        for (key, value) in anisette.dictionary() {
            headers.insert(header_name(&key)?, header_value(&value)?);
        }
        extra.push(("Content-Type".to_owned(), "text/x-xml-plist".to_owned()));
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
            let envelope = plistx::dict_with(|d| {
                d.insert("Header".to_owned(), plistx::dict_with(|_| {}));
                d.insert("Request".to_owned(), Value::Dictionary(body));
            });
            builder = builder.body(plistx::encode_xml(&envelope)?);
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
    let status = value.dict("Status").unwrap_or(&empty);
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
