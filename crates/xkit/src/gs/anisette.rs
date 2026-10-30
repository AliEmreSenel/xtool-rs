//! Anisette data: Apple's device attestation headers.
//!
//! Producing them requires Apple's closed `ADIData` library, so xtool talks to
//! an external anisette server (the `anisette` binary, other anisette servers, …)
//! over HTTP. The base URL is `$XTOOL_ANISETTE_URL`, default
//! `http://127.0.0.1:6969`; the server must answer `GET /anisette` with JSON
//! carrying at least `X-Apple-I-MD`, `X-Apple-I-MD-M` and `X-Apple-I-MD-RINFO`.

use serde::{Deserialize, Serialize};
use serde_json::Value as Json;
use sha2::{Digest, Sha256};

use crate::paths;
use crate::{Error, Result};

/// Sent as `X-Xcode-Version`; identifies the emulated Xcode build.
pub const XCODE_VERSION_KEY: &str = "X-Xcode-Version";
pub const XCODE_VERSION: &str = "26.5 (17F42)";

/// `X-Apple-App-Info` for the developer-services login token.
pub const XCODE_APP_INFO: &str = "com.apple.gs.xcode.auth";

/// `X-MMe-Client-Info`/`User-Agent`, used when the anisette server does not
/// supply them. Format: `<model>:<arch>:<macOS version>`.
pub const DEFAULT_CLIENT_INFO: &str = "MacBookPro16,2:x86_64:12.5";
pub const DEFAULT_USER_AGENT: &str = "akd/1.0 CFNetwork/1410.1 Darwin/23.6.0";

/// The virtual machine identity Grand Slam sees. The device ID is generated
/// once and stored, so re-logins keep working as the same "Mac".
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub device_id: String,
    pub client_info: String,
    pub user_agent: String,
}

impl DeviceInfo {
    /// Load from `$XTOOL_HOME/device.json`, creating it on first use.
    /// `$XTOOL_CLIENT_INFO`, `$XTOOL_USER_AGENT` and `$XTOOL_DEVICE_ID` override.
    pub fn load() -> Result<Self> {
        let path = paths::home()?.join("device.json");
        let stored: Option<Self> = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok());
        let fresh = stored.is_none();
        let mut info = stored.unwrap_or_else(|| Self {
            device_id: uuid::Uuid::new_v4().to_string(),
            client_info: DEFAULT_CLIENT_INFO.to_owned(),
            user_agent: DEFAULT_USER_AGENT.to_owned(),
        });
        if let Ok(v) = std::env::var("XTOOL_CLIENT_INFO") {
            info.client_info = v;
        }
        if let Ok(v) = std::env::var("XTOOL_USER_AGENT") {
            info.user_agent = v;
        }
        if let Ok(v) = std::env::var("XTOOL_DEVICE_ID") {
            info.device_id = v;
        }
        if fresh {
            paths::write_atomic(&path, &serde_json::to_vec_pretty(&info)?)?;
        }
        Ok(info)
    }

    pub fn dictionary(&self) -> Vec<(String, String)> {
        vec![
            ("X-MMe-Client-Info".to_owned(), self.client_info.clone()),
            ("X-Mme-Device-Id".to_owned(), self.device_id.clone()),
        ]
    }
}

fn hex_upper(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02X}")).collect()
}

/// One set of attestation headers, valid for a single request.
#[derive(Debug, Clone)]
pub struct AnisetteData {
    pub locale: String,
    pub timezone: String,
    pub client_time: String,
    pub routing_info: String,
    pub machine_id: String,
    pub local_user_id: String,
    pub one_time_password: String,
    pub device: DeviceInfo,
}

impl AnisetteData {
    /// `GET {anisette}/anisette`.
    pub async fn fetch(http: &reqwest::Client) -> Result<Self> {
        let base = paths::anisette_url();
        let url = format!("{}/anisette", base.trim_end_matches('/'));
        let response = http.get(&url).send().await.map_err(|e| {
            Error::msg(format!(
                "cannot reach the anisette server at {base}: {e}\n\
                 Start it, then set $XTOOL_ANISETTE_URL if it is not on {base}."
            ))
        })?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(Error::Api {
                status: status.as_u16(),
                url,
                body,
            });
        }
        let json: Json = response.json().await.map_err(|e| {
            Error::msg(format!(
                "anisette server at {base} returned a non-JSON response: {e}"
            ))
        })?;

        let field = |key: &str| -> Option<String> {
            match json.get(key) {
                Some(Json::String(s)) => Some(s.clone()),
                Some(Json::Number(n)) => Some(n.to_string()),
                _ => None,
            }
        };

        let mut device = DeviceInfo::load()?;
        if let Some(v) = field("X-MMe-Client-Info") {
            device.client_info = v;
        }
        if let Some(v) = field("User-Agent") {
            device.user_agent = v;
        }
        if let Some(v) = field("X-Mme-Device-Id") {
            device.device_id = v;
        }

        let required = |key: &str| -> Result<String> {
            field(key).ok_or_else(|| {
                Error::msg(format!(
                    "the anisette server at {base} did not return the required header {key}"
                ))
            })
        };

        let one_time_password = required("X-Apple-I-MD")?;
        let machine_id = required("X-Apple-I-MD-M")?;
        let routing_info = required("X-Apple-I-MD-RINFO")?;
        // X-Apple-I-MD-LU is SHA-256 of the provisioning user's UUID; fall back
        // to our own device ID when the server keeps provisioning state locally.
        let local_user_id = field("X-Apple-I-MD-LU")
            .unwrap_or_else(|| hex_upper(&Sha256::digest(device.device_id.as_bytes())));

        Ok(Self {
            locale: "en_US".to_owned(),
            timezone: "UTC".to_owned(),
            client_time: chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
            routing_info,
            machine_id,
            local_user_id,
            one_time_password,
            device,
        })
    }

    /// Headers plus the matching `cpd` (client provisioning data) body keys.
    pub fn dictionary(&self) -> Vec<(String, String)> {
        let mut out = vec![
            ("X-Apple-Locale".to_owned(), self.locale.clone()),
            ("X-Apple-I-TimeZone".to_owned(), self.timezone.clone()),
            ("X-Apple-I-Client-Time".to_owned(), self.client_time.clone()),
            ("X-Apple-I-MD-RINFO".to_owned(), self.routing_info.clone()),
            ("X-Apple-I-MD-M".to_owned(), self.machine_id.clone()),
            ("X-Apple-I-MD-LU".to_owned(), self.local_user_id.clone()),
            ("X-Apple-I-MD".to_owned(), self.one_time_password.clone()),
        ];
        out.extend(self.device.dictionary());
        out
    }
}
