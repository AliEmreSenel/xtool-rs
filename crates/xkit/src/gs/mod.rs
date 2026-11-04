//! Grand Slam: Apple ID authentication.
//!
//! The login handshake is SRP-6a ([`srp`]) with PBKDF2 password stretching,
//! wrapped in the XML-plist RPC of [`client`]. A successful handshake yields a
//! [`LoginData`] (adsid + session token + `sk`), from which [`apptokens`]
//! derives per-app tokens — including the developer-services token the `ds`
//! module authenticates with.

pub mod anisette;
pub mod apptokens;
pub mod client;
pub mod srp;

pub use anisette::{AnisetteData, DeviceInfo};
pub use apptokens::{AppToken, XCODE_APP};
pub use client::{Endpoints, GrandSlamClient};

use base64::Engine as _;
use plist::Value;

use crate::plistx::{self, DictExt};
use crate::{Error, Result};

use client::api_status;

/// The authenticated Apple ID session.
#[derive(Debug, Clone)]
pub struct LoginData {
    pub adsid: String,
    pub idms_token: String,
    /// `sk`: the session key used for app tokens and payload decryption.
    pub sk: Vec<u8>,
    pub cookie: Vec<u8>,
}

impl LoginData {
    /// `X-Apple-Identity-Token` for 2FA requests.
    pub fn identity_token(&self) -> String {
        base64::engine::general_purpose::STANDARD
            .encode(format!("{}:{}", self.adsid, self.idms_token))
    }
}

/// Prompts the user for a 2FA code; implemented by the CLI.
pub trait TwoFactorDelegate {
    fn prefer_sms(&self) -> bool {
        false
    }
    fn select_phone(&mut self, phones: &[(i64, String)]) -> Result<i64> {
        phones
            .first()
            .map(|p| p.0)
            .ok_or_else(|| Error::msg("Apple returned no trusted phone numbers"))
    }
    fn fetch_code(&mut self) -> Result<String>;
    fn notify(&mut self, message: &str);
}

/// Log in. Apple IDs must be lowercase for SRP, as upstream notes.
pub async fn login(
    client: &GrandSlamClient,
    username: &str,
    password: &str,
    twofa: &mut dyn TwoFactorDelegate,
) -> Result<LoginData> {
    let username = username.trim().to_lowercase();
    let attempt = authenticate(client, &username, password).await?;
    match attempt {
        LoginResult::Success(login) => Ok(login),
        LoginResult::TwoFactor {
            login,
            mode,
            code_sent,
        } => {
            if twofa.prefer_sms() {
                let phone = request_sms(client, &login, twofa).await?;
                validate_sms(client, &login, phone, twofa).await?;
            } else if code_sent {
                twofa.notify("Apple requires a verification code; use --sms if this account has no trusted Apple device.");
                let endpoints = client.endpoints().await?;
                validate_code(client, &login, &endpoints.validate_code, twofa).await?;
            } else {
                two_factor(client, &login, mode.as_deref(), twofa).await?;
            }
            match authenticate(client, &username, password).await? {
                LoginResult::Success(login) => Ok(login),
                LoginResult::TwoFactor { .. } => Err(Error::msg(
                    "two-factor authentication did not complete; try `xtool auth login` again",
                )),
            }
        }
    }
}

enum LoginResult {
    Success(LoginData),
    TwoFactor {
        login: LoginData,
        mode: Option<String>,
        code_sent: bool,
    },
}

async fn authenticate(
    client: &GrandSlamClient,
    username: &str,
    password: &str,
) -> Result<LoginResult> {
    let mut srp = srp::SrpClient::new();
    srp.add_str(&["s2k", "s2k_fo"].join(","));
    srp.add_str("|");

    let parameters = plistx::dict_of(|d| {
        d.insert(
            "ps".to_owned(),
            Value::from(vec![Value::from("s2k"), Value::from("s2k_fo")]),
        );
        d.insert("A2k".to_owned(), Value::Data(srp.public_a()));
    });
    let init = client.operation("init", username, parameters).await?;

    let protocol = init
        .str("sp")
        .ok_or_else(|| Error::msg("init response has no `sp`"))?;
    srp.add_str("|");
    srp.add_str(protocol);

    let salt = init
        .data("s")
        .ok_or_else(|| Error::msg("init response has no `s`"))?;
    let iterations = init
        .int("i")
        .ok_or_else(|| Error::msg("init response has no `i`"))? as u32;
    let server_public = init
        .data("B")
        .ok_or_else(|| Error::msg("init response has no `B`"))?;

    let m1 = srp.process_challenge(
        username,
        password,
        salt,
        iterations,
        protocol == "s2k_fo",
        server_public,
    )?;

    let parameters = plistx::dict_of(|d| {
        d.insert(
            "c".to_owned(),
            Value::from(init.str("c").unwrap_or_default().to_owned()),
        );
        d.insert("M1".to_owned(), Value::Data(m1));
    });
    let complete = client.operation("complete", username, parameters).await?;

    let m2 = complete
        .data("M2")
        .ok_or_else(|| Error::msg("complete response has no `M2`"))?;
    let spd = complete
        .data("spd")
        .ok_or_else(|| Error::msg("complete response has no `spd`"))?;
    let np = complete
        .data("np")
        .ok_or_else(|| Error::msg("complete response has no `np`"))?;

    srp.add_str("|");
    srp.add_data(spd);
    srp.add_str("|");
    if let Some(sc) = complete.data("sc") {
        srp.add_data(sc);
    }
    srp.add_str("|");

    if !srp.verify_hamk(m2) {
        return Err(Error::msg(
            "the server's session proof did not match (check your password)",
        ));
    }
    if !srp.verify_neg_proto(np)? {
        return Err(Error::msg(
            "the login response failed its integrity check; refusing to continue",
        ));
    }

    let plaintext = srp.decrypt_cbc(spd)?;
    let dict = plistx::expect_dict(plistx::decode(&plaintext)?)?;
    let login = LoginData {
        adsid: dict
            .str("adsid")
            .ok_or_else(|| Error::msg("`spd` has no adsid"))?
            .to_owned(),
        idms_token: dict
            .str("GsIdmsToken")
            .ok_or_else(|| Error::msg("`spd` has no GsIdmsToken"))?
            .to_owned(),
        sk: dict
            .data("sk")
            .ok_or_else(|| Error::msg("`spd` has no sk"))?
            .to_vec(),
        cookie: dict
            .data("c")
            .ok_or_else(|| Error::msg("`spd` has no cookie"))?
            .to_vec(),
    };

    if let Some((mode, code_sent)) = two_factor_challenge(&complete, &dict) {
        return Ok(LoginResult::TwoFactor {
            login,
            mode,
            code_sent,
        });
    }
    Ok(LoginResult::Success(login))
}

fn two_factor_challenge(
    response: &plist::Dictionary,
    payload: &plist::Dictionary,
) -> Option<(Option<String>, bool)> {
    let status = response.dict("Status");
    let code_sent = status.and_then(|s| s.int("hsc")) == Some(409);
    let mode = status
        .and_then(|s| s.str("au"))
        .filter(|s| !s.is_empty())
        .or_else(|| payload.str("url").filter(|s| !s.is_empty()));
    if code_sent || mode.is_some() || payload.int("status-code") == Some(409) {
        Some((mode.map(str::to_owned), code_sent))
    } else {
        None
    }
}

/// Ask Apple for a code, then validate it. Mirrors
/// `GrandSlamTwoFactorAuthenticateOperation`: SMS on request, trusted device
/// otherwise, code validation last.
async fn two_factor(
    client: &GrandSlamClient,
    login: &LoginData,
    mode: Option<&str>,
    delegate: &mut dyn TwoFactorDelegate,
) -> Result<()> {
    let endpoints = client.endpoints().await?;
    match mode {
        Some("secondaryAuth") => match request_sms(client, login, delegate).await {
            Ok(phone) => validate_sms(client, login, phone, delegate).await,
            Err(e) if api_status(&e) == Some(403) => {
                delegate.notify("could not send an SMS code; falling back to a trusted device");
                trusted_device(client, login, &endpoints, delegate).await
            }
            Err(e) => Err(e),
        },
        Some("trustedDeviceSecondaryAuth") => {
            trusted_device(client, login, &endpoints, delegate).await
        }
        // 2FA requested without a mode: just accept a code.
        _ => validate_code(client, login, &endpoints.validate_code, delegate).await,
    }
}

async fn request_sms(
    client: &GrandSlamClient,
    login: &LoginData,
    delegate: &mut dyn TwoFactorDelegate,
) -> Result<i64> {
    let page = client
        .sms_request(
            reqwest::Method::GET,
            "https://gsa.apple.com/auth",
            login,
            None,
        )
        .await?;
    let phones = sms_phone_numbers(&page)?;
    let phone = delegate.select_phone(&phones)?;
    client
        .sms_request(
            reqwest::Method::PUT,
            "https://gsa.apple.com/auth/verify/phone",
            login,
            Some(serde_json::json!({"phoneNumber": {"id": phone}, "mode": "sms"})),
        )
        .await?;
    delegate.notify("Apple's SMS endpoint accepted the verification request.");
    Ok(phone)
}

fn sms_phone_numbers(page: &str) -> Result<Vec<(i64, String)>> {
    for script in page.split("<script").skip(1) {
        let Some((attributes, rest)) = script.split_once('>') else {
            continue;
        };
        if !attributes.contains("boot_args") {
            continue;
        }
        let Some((body, _)) = rest.split_once("</script>") else {
            continue;
        };
        let value: serde_json::Value = serde_json::from_str(body)?;
        let phones = value
            .pointer("/direct/phoneNumberVerification/trustedPhoneNumbers")
            .and_then(|v| v.as_array())
            .ok_or_else(|| Error::msg("Apple's auth page returned no trusted phone numbers"))?;
        let phones: Vec<_> = phones
            .iter()
            .filter_map(|phone| {
                let id = phone.get("id")?.as_i64().filter(|id| *id > 0)?;
                let label = phone
                    .get("numberWithDialCode")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Trusted phone number");
                Some((id, label.to_owned()))
            })
            .collect();
        if phones.is_empty() {
            return Err(Error::msg("Apple returned no usable trusted phone numbers"));
        }
        return Ok(phones);
    }
    Err(Error::msg(
        "Apple's auth page did not include phone verification data",
    ))
}

async fn validate_sms(
    client: &GrandSlamClient,
    login: &LoginData,
    phone: i64,
    delegate: &mut dyn TwoFactorDelegate,
) -> Result<()> {
    for attempt in 1..=3 {
        let code = delegate.fetch_code()?;
        match client
            .sms_request(
                reqwest::Method::POST,
                "https://gsa.apple.com/auth/verify/phone/securitycode",
                login,
                Some(serde_json::json!({"phoneNumber": {"id": phone}, "securityCode": {"code": code}, "mode": "sms"})),
            )
            .await
        {
            Ok(_) => return Ok(()),
            Err(e) if api_status(&e) == Some(403) && attempt < 3 => {
                delegate.notify("that code was not accepted");
            }
            Err(e) => return Err(e),
        }
    }
    Err(Error::msg("verification code rejected"))
}

async fn trusted_device(
    client: &GrandSlamClient,
    login: &LoginData,
    endpoints: &Endpoints,
    delegate: &mut dyn TwoFactorDelegate,
) -> Result<()> {
    match client
        .get_two_factor(&endpoints.trusted_device_secondary_auth, login, vec![])
        .await
    {
        Ok(()) => {}
        Err(e) if api_status(&e) == Some(403) => delegate.notify(
            "Apple refused to push a code to your devices; generate one manually \
             (Settings > your name > Sign-In & Security)",
        ),
        Err(e) => return Err(e),
    }
    validate_code(client, login, &endpoints.validate_code, delegate).await
}

async fn validate_code(
    client: &GrandSlamClient,
    login: &LoginData,
    url: &str,
    delegate: &mut dyn TwoFactorDelegate,
) -> Result<()> {
    for attempt in 1..=3 {
        let code = delegate.fetch_code()?;
        match client
            .get_two_factor(url, login, vec![("security-code".to_owned(), code)])
            .await
        {
            Ok(()) => return Ok(()),
            Err(e) if api_status(&e) == Some(403) && attempt < 3 => {
                delegate.notify("that code was not accepted");
            }
            Err(e) => return Err(e),
        }
    }
    Err(Error::msg("verification code rejected"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sms_discovery_uses_apples_numeric_phone_id() {
        let page = r#"<html><script type="application/json" class="boot_args">
            {"direct":{"phoneNumberVerification":{"trustedPhoneNumbers":[
                {"id":7,"numberWithDialCode":"+** *** **42"}
            ]}}}
            </script></html>"#;
        assert_eq!(
            sms_phone_numbers(page).unwrap(),
            vec![(7, "+** *** **42".into())]
        );
        assert!(sms_phone_numbers("<html>Sign in</html>").is_err());
        assert!(sms_phone_numbers(r#"<script class="boot_args">{"direct":{"phoneNumberVerification":{"trustedPhoneNumbers":[]}}}</script>"#).is_err());
    }

    #[test]
    fn a_modern_complete_requires_verification_without_an_au_or_spd_status_code() {
        let response = plistx::expect_dict(plistx::from_json(&serde_json::json!({
            "Status": {"ec": 0, "hsc": 409}
        })))
        .unwrap();
        assert_eq!(
            two_factor_challenge(&response, &plist::Dictionary::new()),
            Some((None, true))
        );
        let success = plistx::expect_dict(plistx::from_json(&serde_json::json!({
            "Status": {"ec": 0, "hsc": 200, "au": ""}
        })))
        .unwrap();
        assert_eq!(
            two_factor_challenge(&success, &plist::Dictionary::new()),
            None
        );
    }

    #[test]
    fn the_legacy_payload_can_select_sms() {
        let payload = plistx::expect_dict(plistx::from_json(&serde_json::json!({
            "status-code": 409, "url": "secondaryAuth"
        })))
        .unwrap();
        assert_eq!(
            two_factor_challenge(&plist::Dictionary::new(), &payload),
            Some((Some("secondaryAuth".into()), false))
        );
    }
}
