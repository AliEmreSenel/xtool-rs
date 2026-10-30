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
        LoginResult::TwoFactor { login, mode } => {
            two_factor(client, &login, mode.as_deref(), twofa).await?;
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

    if dict.int("status-code").unwrap_or_default() == 409 {
        return Ok(LoginResult::TwoFactor {
            login,
            mode: dict.str("url").map(str::to_owned),
        });
    }
    Ok(LoginResult::Success(login))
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
        Some("secondaryAuth") => match request_sms(client, login).await {
            Ok(()) => validate_sms(client, login, delegate).await,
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

async fn request_sms(client: &GrandSlamClient, login: &LoginData) -> Result<()> {
    let body = plistx::dict_of(|d| {
        d.insert(
            "serverInfo".to_owned(),
            plistx::dict_with(|s| {
                s.insert("phoneNumber.id".to_owned(), Value::from("1"));
            }),
        );
    });
    client
        .post_two_factor(
            "https://gsa.apple.com/auth/verify/phone/put?mode=sms",
            login,
            body,
            vec![],
        )
        .await
}

async fn validate_sms(
    client: &GrandSlamClient,
    login: &LoginData,
    delegate: &mut dyn TwoFactorDelegate,
) -> Result<()> {
    for attempt in 1..=3 {
        let code = delegate.fetch_code()?;
        let body = plistx::dict_of(|d| {
            d.insert("securityCode.code".to_owned(), Value::from(code));
            d.insert(
                "serverInfo".to_owned(),
                plistx::dict_with(|s| {
                    s.insert("mode".to_owned(), Value::from("sms"));
                    s.insert("phoneNumber.id".to_owned(), Value::from("1"));
                }),
            );
        });
        match client
            .post_two_factor(
                "https://gsa.apple.com/auth/verify/phone/securitycode?referrer=/auth/verify/phone/put",
                login,
                body,
                vec![],
            )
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
