//! Anisette data: Apple's device attestation headers.
//!
//! xtool mints them itself. Apple's own attestation library — the
//! `libstoreservicescore.so` + `libCoreADI.so` pair Apple ships in the Apple
//! Music APK — is mapped into this process (see [`loader`]), provisioned
//! against Grand Slam (see [`provider`]), and asked for passwords from then
//! on. Provisioning needs no Apple ID; its state lives in
//! `$XTOOL_HOME/anisette`, the machine identity in `$XTOOL_HOME/device.json`.
//!
//! `$XTOOL_ANISETTE_URL` opts out: set it to the base URL of an external
//! anisette server (the `anisette` binary, other anisette servers, …) answering
//! `GET /anisette` with JSON carrying at least `X-Apple-I-MD`,
//! `X-Apple-I-MD-M` and `X-Apple-I-MD-RINFO`, and xtool asks it instead.

pub mod adi;
mod hooks;
pub mod loader;
mod provider;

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

/// The device the built-in provider provisions as. The attestation libraries
/// are Apple's *Android* ADI, so Grand Slam must be told an Android client:
/// a Mac client-info carrying an Android machine id is refused (-80045), and
/// naming `com.apple.dt.Xcode` is refused at Apple's edge outright — every
/// `GsService2` request comes back a 190-byte HTML 503, whatever else it
/// carries.
/// `$XTOOL_CLIENT_INFO`/`$XTOOL_USER_AGENT` override.
pub const DEFAULT_CLIENT_INFO: &str = "<Pixel 7> <Android;14;UQ1A.240205.002> \
                                       <com.apple.AuthKit/1 (com.apple.akd/1.0)>";
/// The akd daemon the client-info reports: Apple's own auth agent, the agent
/// the GSA edge accepts for these requests.
pub const DEFAULT_USER_AGENT: &str = "akd/1.0 CFNetwork/808.1.4";

/// The user agent of files written before the edge started screening it;
/// reloaded files adopt the current one.
const STALE_USER_AGENT: &str = "akd/1.0 CFNetwork/1410.1 Darwin/23.6.0";

/// The virtual machine identity Grand Slam sees: one UUID, stored once in
/// `$XTOOL_HOME/device.json` so re-logins keep working as the same "Mac".
/// Everything else derives from it, exactly as the reference's
/// `ADIDataProvider` does — the device id is its `localUserUID.uuidString`,
/// the user id is that string's SHA-256, and the attestation library is
/// provisioned as the UUID's 16 bytes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub device_id: String,
    pub client_info: String,
    pub user_agent: String,
    /// `X-Apple-I-MD-LU`: SHA-256 of `device_id`, in upper-case hex.
    #[serde(default)]
    pub local_user_id: String,
    /// `X-Apple-I-MD-RINFO`: the routing class provisioning assigned, as
    /// `midFinishProvisioning` reports it.
    #[serde(default = "default_routing_info")]
    pub routing_info: String,
}

fn default_routing_info() -> String {
    provider::ROUTING_INFO.to_owned()
}

impl DeviceInfo {
    /// Load from `$XTOOL_HOME/device.json`, creating it on first use.
    /// `$XTOOL_CLIENT_INFO`, `$XTOOL_USER_AGENT` and `$XTOOL_DEVICE_ID` override.
    pub fn load() -> Result<Self> {
        let path = device_path()?;
        // "Absent" is fresh; "unreadable or corrupt" is an error. Minting a
        // new device id over a file we failed to read leaves the provisioning
        // key material bound to the old identifier, and every later request
        // attests for a device that was never provisioned, forever.
        let stored: Option<Self> = match std::fs::read(&path) {
            Ok(bytes) => Some(serde_json::from_slice(&bytes).map_err(|e| {
                Error::msg(format!(
                    "{} is corrupt ({e}) — move it away to start over with a fresh identity",
                    path.display()
                ))
            })?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        let fresh = stored.is_none();
        let mut info = stored.unwrap_or_else(|| Self {
            device_id: uuid::Uuid::new_v4().to_string().to_uppercase(),
            client_info: DEFAULT_CLIENT_INFO.to_owned(),
            user_agent: DEFAULT_USER_AGENT.to_owned(),
            local_user_id: String::new(),
            routing_info: default_routing_info(),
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
        // The user id is SHA-256 of the device id, always. Files written
        // before the built-in provider have none, and a stored pair that
        // disagrees (a persisted $XTOOL_DEVICE_ID override) would name two
        // devices in every request.
        let derived = info.local_user_id != local_user_id(&info.device_id);
        if derived {
            info.local_user_id = local_user_id(&info.device_id);
        }
        // Files written under the identity the edge now refuses keep their
        // machine id — provisioning binds to it — and adopt the working
        // client identity.
        let rebased =
            info.client_info.contains("com.apple.dt.Xcode") || info.user_agent == STALE_USER_AGENT;
        if rebased {
            if info.client_info.contains("com.apple.dt.Xcode") {
                info.client_info = DEFAULT_CLIENT_INFO.to_owned();
            }
            if info.user_agent == STALE_USER_AGENT {
                info.user_agent = DEFAULT_USER_AGENT.to_owned();
            }
        }
        if fresh || derived || rebased {
            paths::write_atomic(&path, &serde_json::to_vec_pretty(&info)?)?;
        }
        Ok(info)
    }

    /// Persist the routing class onto the durable record's own values, so
    /// in-memory `$XTOOL_*` overrides never become the stored identity.
    pub(crate) fn update_routing_info(routing_info: &str) -> Result<()> {
        let path = device_path()?;
        let Ok(bytes) = std::fs::read(&path) else {
            return Ok(());
        };
        let mut info: Self = serde_json::from_slice(&bytes)?;
        if info.routing_info != routing_info {
            info.routing_info = routing_info.to_owned();
            paths::write_atomic(&path, &serde_json::to_vec_pretty(&info)?)?;
        }
        Ok(())
    }

    pub fn dictionary(&self) -> Vec<(String, String)> {
        vec![
            ("X-MMe-Client-Info".to_owned(), self.client_info.clone()),
            ("X-Mme-Device-Id".to_owned(), self.device_id.clone()),
        ]
    }
}

fn device_path() -> Result<std::path::PathBuf> {
    Ok(paths::home()?.join("device.json"))
}

/// `X-Apple-I-MD-LU`: SHA-256 of the device id in upper-case hex, the way
/// `ADIDataProvider` derives the provisioning user's id from its UUID.
fn local_user_id(device_id: &str) -> String {
    Sha256::digest(device_id.as_bytes())
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect()
}

/// `ADISetAndroidID`: the 16 bytes of the device UUID — the identifier the
/// reference hands the library, and the one provisioning binds to, so it must
/// be the very id `X-Mme-Device-Id` reports.
pub(crate) fn adi_identifier(device_id: &str) -> Result<[u8; 16]> {
    uuid::Uuid::parse_str(device_id)
        .map(|id| *id.as_bytes())
        .map_err(|_| {
            Error::msg(format!(
                "the device id {device_id} is not a UUID; $XTOOL_DEVICE_ID must be one"
            ))
        })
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
    pub serial_number: Option<String>,
    pub device: DeviceInfo,
}

impl AnisetteData {
    /// One fresh set of headers. The built-in provider mints them locally;
    /// `$XTOOL_ANISETTE_URL` delegates to an anisette server instead.
    pub async fn fetch(http: &reqwest::Client) -> Result<Self> {
        match paths::anisette_url() {
            Some(base) => Self::from_server(http, &base).await,
            None => match paths::anisette_command()? {
                Some(command) => Self::from_command(http, &command).await,
                None => provider::fetch(http).await,
            },
        }
    }

    async fn from_command(http: &reqwest::Client, command: &[String]) -> Result<Self> {
        use std::process::Stdio;
        use tokio::io::AsyncReadExt;
        let mut child = tokio::process::Command::new(&command[0])
            .args(&command[1..])
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let mut stdout = child.stdout.take().unwrap().take(1024 * 1024 + 1);
        let mut stderr = child.stderr.take().unwrap().take(4097);
        let (mut bytes, mut errors) = (Vec::new(), Vec::new());
        let (_, _, status) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            tokio::try_join!(
                stdout.read_to_end(&mut bytes),
                stderr.read_to_end(&mut errors),
                child.wait()
            )
        })
        .await
        .map_err(|_| Error::msg("local anisette helper timed out after 30 seconds"))??;
        if !status.success() {
            return Err(Error::msg(format!(
                "local anisette helper failed ({status}): {}",
                String::from_utf8_lossy(&errors)
            )));
        }
        if bytes.len() > 1024 * 1024 {
            return Err(Error::msg("local anisette helper output exceeds 1 MiB"));
        }
        let json = serde_json::from_slice(&bytes)
            .map_err(|e| Error::msg(format!("local anisette helper returned invalid JSON: {e}")))?;
        Self::from_json(http, json, None).await
    }

    /// `GET {anisette}/anisette` on an external server, falling back to
    /// `GET {anisette}`: servers fork on the path. The Anisette-v3 family
    /// answers `/anisette`; mac-ani.jkcoxson.com answers the root with the
    /// header JSON and `/anisette` with 404 (measured) — asking only one
    /// spelling loses the other family.
    async fn from_server(http: &reqwest::Client, base: &str) -> Result<Self> {
        let base = base.trim_end_matches('/');
        let mut url = format!("{base}/anisette");
        let mut response = http.get(&url).send().await.map_err(|e| {
            Error::msg(format!(
                "cannot reach the anisette server at {base}: {e}\n\
                 Start it, then set $XTOOL_ANISETTE_URL if it is not on {base}."
            ))
        })?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            url = base.to_string();
            response = http.get(&url).send().await.map_err(|e| {
                Error::msg(format!("cannot reach the anisette server at {url}: {e}"))
            })?;
        }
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

        Self::from_json(http, json, Some(base)).await
    }

    async fn from_json(http: &reqwest::Client, json: Json, server: Option<&str>) -> Result<Self> {
        let base = server.unwrap_or("local helper");

        let field = |key: &str| -> Option<String> {
            match json.get(key) {
                // An empty string is an answer that says nothing: accept it
                // and we send a legal header carrying no attestation.
                Some(Json::String(s)) if !s.is_empty() => Some(s.clone()),
                Some(Json::Number(n)) => Some(n.to_string()),
                _ => None,
            }
        };

        if server.is_none() {
            for key in [
                "X-MMe-Client-Info",
                "User-Agent",
                "X-Mme-Device-Id",
                "X-Apple-I-MD-LU",
                "X-Apple-I-Client-Time",
            ] {
                if field(key).is_none() {
                    return Err(Error::msg(format!(
                        "local anisette helper omitted {key}; refusing to mix device identities"
                    )));
                }
            }
        }
        let mut device = DeviceInfo::load()?;
        let mut identity = (field("X-MMe-Client-Info"), field("User-Agent"));
        if identity.0.is_none() || identity.1.is_none() {
            let server = server
                .ok_or_else(|| Error::msg("local anisette helper omitted its client identity"))?;
            // A server that keeps its identity to itself publishes it at the
            // v3 client-info endpoint, and that is the identity its data is
            // minted for — ask it. Failing to
            // ask is fatal: our client-info under the server's OTP is the
            // mixed-identity request the edge refuses, per request, silently.
            let info_url = format!("{}/v3/client_info", server.trim_end_matches('/'));
            let json: Json = http
                .get(&info_url)
                .send()
                .await
                .map_err(|e| Error::msg(format!("cannot read the identity at {info_url}: {e}")))?
                .json()
                .await
                .map_err(|e| Error::msg(format!("{info_url} returned a non-JSON response: {e}")))?;
            let get = |key: &str| {
                json.get(key)
                    .and_then(Json::as_str)
                    .filter(|v| !v.is_empty())
                    .map(str::to_owned)
            };
            // Servers name the pair both ways: camelCase and snake_case
            // (mac-ani.jkcoxson.com answers /v3/client_info in snake_case);
            // accepting one spelling silently keeps the Mac identity the
            // data is minted for. The device id is the identity's third leg.
            identity.0 = identity
                .0
                .or_else(|| get("clientInfo"))
                .or_else(|| get("client_info"));
            identity.1 = identity
                .1
                .or_else(|| get("userAgent"))
                .or_else(|| get("user_agent"));
            if let Some(id) = get("deviceID").or_else(|| get("device_id")) {
                device.device_id = id;
            }
        }
        if let Some(v) = identity.0 {
            device.client_info = v;
        }
        if let Some(v) = identity.1 {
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
        // X-Apple-I-MD-LU is SHA-256 of the provisioning user's UUID; fall
        // back to our own derivation when the server keeps it to itself.
        let local_user_id =
            field("X-Apple-I-MD-LU").unwrap_or_else(|| local_user_id(&device.device_id));
        device.local_user_id = local_user_id.clone();
        device.routing_info = routing_info.clone();

        Ok(Self {
            locale: field("X-Apple-Locale").unwrap_or_else(|| "en_US".to_owned()),
            timezone: field("X-Apple-I-TimeZone").unwrap_or_else(|| "UTC".to_owned()),
            // The OTP was minted in the server's 30-second window: prefer
            // its timestamp, so the pair belongs to one clock.
            client_time: field("X-Apple-I-Client-Time")
                .unwrap_or_else(|| chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()),
            routing_info,
            machine_id,
            local_user_id,
            one_time_password,
            serial_number: field("X-Apple-I-SRL-NO"),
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
        if let Some(serial) = &self.serial_number {
            out.push(("X-Apple-I-SRL-NO".to_owned(), serial.clone()));
        }
        out
    }
}
