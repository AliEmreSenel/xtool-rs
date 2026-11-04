//! Anisette without a server: provision this machine and mint its one-time
//! passwords with Apple's own attestation library.
//!
//! The handshake is the one AuthKit performs, as the reference's
//! `ADIDataProvider` drives it. A Grand Slam lookup publishes the service
//! URLs, `midStartProvisioning` answers with `spim`, the library turns that
//! into a `cpim` plus a session, `midFinishProvisioning` trades the `cpim`
//! for `ptm`/`tk` plus the routing class, the library accepts them and stores
//! its key material in `$XTOOL_HOME/anisette`. From then on it answers the
//! passwords itself. Provisioning is anonymous: it needs no Apple ID, only
//! the machine identity in `$XTOOL_HOME/device.json`.

use std::path::{Path, PathBuf};

use base64::Engine as _;
use plist::Value;

use super::adi::Adi;
use super::{AnisetteData, DeviceInfo};
use crate::gs::client::{check_status, lookup_endpoints};
use crate::plistx::{self, DictExt};
use crate::{paths, Error, Result};

/// The device slot AuthKit provisions; every anisette provider uses `-2`.
pub(crate) const DS_ID: u64 = -2i64 as u64;

/// `X-Apple-I-MD-RINFO`, until provisioning answers with the real one.
pub(super) const ROUTING_INFO: &str = "17106176";

/// Apple ships the attestation natives inside the Apple Music APK.
const NATIVES_URL: &str =
    "https://apps.mzstatic.com/content/android-apple-music-apk/applemusic.apk";
const NATIVES: [&str; 2] = ["libCoreADI.so", "libstoreservicescore.so"];

/// One mapped library for the whole process: it keeps provisioning state in
/// globals, and the mutex serialises the calls into it.
static PROVIDER: tokio::sync::OnceCell<tokio::sync::Mutex<Adi>> =
    tokio::sync::OnceCell::const_new();

pub(super) async fn fetch(http: &reqwest::Client) -> Result<AnisetteData> {
    let mut device = DeviceInfo::load()?;
    let mutex = PROVIDER
        .get_or_try_init(|| async {
            Adi::open(&natives(http).await?, &device).map(tokio::sync::Mutex::new)
        })
        .await?;
    let adi = mutex.lock().await;
    if !adi.is_provisioned(DS_ID)? {
        let routing_info = provision(&adi, &device, http).await?;
        // Persist onto the durable record's own values: the in-memory copy
        // may carry $XTOOL_* overrides, and a one-off test id must not
        // become the machine's stored identity.
        DeviceInfo::update_routing_info(&routing_info)?;
        device.routing_info = routing_info;
    }
    let (otp, machine_id) = adi.request_otp(DS_ID)?;
    let base64 = base64::engine::general_purpose::STANDARD;
    Ok(AnisetteData {
        locale: "en_US".to_owned(),
        timezone: "UTC".to_owned(),
        client_time: chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
        routing_info: device.routing_info.clone(),
        machine_id: base64.encode(machine_id),
        local_user_id: device.local_user_id.clone(),
        one_time_password: base64.encode(otp),
        serial_number: None,
        device,
    })
}

/// The directory holding both natives, downloading them from Apple once.
/// `$XTOOL_ANISETTE_LIBS` points at a directory that already has them.
async fn natives(http: &reqwest::Client) -> Result<PathBuf> {
    let dir = match std::env::var_os("XTOOL_ANISETTE_LIBS") {
        Some(dir) => PathBuf::from(dir),
        None => {
            let dir = paths::anisette_lib_dir()?;
            if !NATIVES.iter().all(|name| dir.join(name).is_file()) {
                unpack(&dir, http).await?;
            }
            dir
        }
    };
    for name in NATIVES {
        if !dir.join(name).is_file() {
            return Err(Error::msg(format!("{} contains no {name}", dir.display())));
        }
    }
    Ok(dir)
}

async fn unpack(dir: &Path, http: &reqwest::Client) -> Result<()> {
    println!("Fetching Apple's attestation natives (~60 MB, once)");
    let bytes = http.get(NATIVES_URL).send().await?.bytes().await?;
    paths::write_atomic(&paths::cache()?.join("anisette/applemusic.apk"), &bytes)?;
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(&bytes[..]))?;
    let prefix = format!("lib/{}/", paths::anisette_arch()?);
    for name in NATIVES {
        let member = format!("{prefix}{name}");
        let mut entry = archive
            .by_name(&member)
            .map_err(|_| Error::msg(format!("Apple's download has no {member}")))?;
        let mut data = Vec::new();
        std::io::Read::read_to_end(&mut entry, &mut data)?;
        paths::write_atomic(&dir.join(name), &data)?;
    }
    Ok(())
}

/// The handshake AuthKit performs, returning the routing class every later
/// password is reported with.
async fn provision(adi: &Adi, device: &DeviceInfo, http: &reqwest::Client) -> Result<String> {
    let endpoints = lookup_endpoints(http).await?;
    let empty = plistx::dict_with(|d| {
        d.insert("Header".to_owned(), plistx::dict_with(|_| {}));
        d.insert("Request".to_owned(), plistx::dict_with(|_| {}));
    });
    let text = post(
        http,
        &endpoints.mid_start_provisioning,
        device,
        &plistx::encode_xml(&empty)?,
    )
    .await?;
    let spim = decode64(&response_str(&text, "spim")?, "spim")?;

    let (cpim, session) = adi.start_provisioning(DS_ID, &spim)?;
    let finish = finish_provisioning(
        adi,
        device,
        http,
        &endpoints.mid_finish_provisioning,
        &cpim,
        session,
    )
    .await;
    if finish.is_err() {
        // The library keeps a pending session until it is destroyed.
        adi.destroy_provisioning(session);
    }
    finish
}

async fn finish_provisioning(
    adi: &Adi,
    device: &DeviceInfo,
    http: &reqwest::Client,
    url: &str,
    cpim: &[u8],
    session: u32,
) -> Result<String> {
    let body = plistx::dict_with(|d| {
        d.insert("Header".to_owned(), plistx::dict_with(|_| {}));
        d.insert(
            "Request".to_owned(),
            plistx::dict_with(|r| {
                r.insert("cpim".to_owned(), Value::from(encode64(cpim)));
            }),
        );
    });
    let text = post(http, url, device, &plistx::encode_xml(&body)?).await?;
    let value = plistx::expect_dict(plistx::decode(&text)?)?;
    check_status(&value)?;
    let response = value
        .dict("Response")
        .ok_or_else(|| Error::msg("midFinishProvisioning returned no `Response` dictionary"))?;
    let ptm = decode64(
        response
            .str("ptm")
            .ok_or_else(|| Error::msg("midFinishProvisioning returned no `ptm`"))?,
        "ptm",
    )?;
    let tk = decode64(
        response
            .str("tk")
            .ok_or_else(|| Error::msg("midFinishProvisioning returned no `tk`"))?,
        "tk",
    )?;
    let routing_info = response
        .str("X-Apple-I-MD-RINFO")
        .unwrap_or(ROUTING_INFO)
        .to_owned();
    adi.end_provisioning(session, &ptm, &tk)?;
    Ok(routing_info)
}

/// A provisioning POST, headed exactly as the reference's
/// `ADIDataProvider` heads them: the XML plist is typed as such, the machine
/// identity is the only credential, and no user agent is sent — real client
/// agents are what Apple's front door screens, and these requests are not
/// from one.
async fn post(
    http: &reqwest::Client,
    url: &str,
    device: &DeviceInfo,
    body: &[u8],
) -> Result<Vec<u8>> {
    let response = http
        .post(url)
        .header(reqwest::header::CONTENT_TYPE, "text/x-xml-plist")
        .header(reqwest::header::ACCEPT_LANGUAGE, "en_US")
        .header("X-Apple-I-MD-LU", &device.local_user_id)
        .header("X-MMe-Country", "US")
        .header("X-MMe-Client-Info", &device.client_info)
        .header("X-Mme-Device-Id", &device.device_id)
        .body(body.to_vec())
        .send()
        .await?;
    let status = response.status();
    let bytes = response.bytes().await?;
    if !status.is_success() {
        return Err(Error::Api {
            status: status.as_u16(),
            url: url.to_owned(),
            body: String::from_utf8_lossy(&bytes).into_owned(),
        });
    }
    Ok(bytes.to_vec())
}

/// One string out of a Grand Slam envelope, whose `Status` is always the
/// first thing to inspect.
fn response_str(text: &[u8], key: &str) -> Result<String> {
    let value = plistx::expect_dict(plistx::decode(text)?)?;
    check_status(&value)?;
    value
        .dict("Response")
        .and_then(|r| r.str(key))
        .map(str::to_owned)
        .ok_or_else(|| Error::msg(format!("the provisioning response has no `{key}`")))
}

fn encode64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn decode64(text: &str, field: &str) -> Result<Vec<u8>> {
    base64::engine::general_purpose::STANDARD
        .decode(text)
        .map_err(|_| Error::msg(format!("provisioning returned invalid base64 in `{field}`")))
}
