//! App-specific tokens: a `sk`-signed request exchanges the Apple ID session
//! for per-app tokens (`com.apple.gs.xcode.auth` is the one developer services
//! accepts). Mirrors upstream `AppTokens.swift` / `GrandSlamFetchAppTokensOperation.swift`.

use std::collections::HashMap;

use aes::Aes256;
use aes_gcm::aead::{Aead, Nonce, Payload};
use aes_gcm::{aead::consts::U16, AesGcm};
use hmac::{Hmac, KeyInit as _, Mac};
use plist::Value;
use sha2::Sha256;

use crate::plistx::{self, DictExt};
use crate::{Error, Result};

use super::anisette::AnisetteData;
use super::client::GrandSlamClient;
use super::LoginData;

/// The app token developer services (and thus `xtool ds`) authenticates with.
pub const XCODE_APP: &str = "com.apple.gs.xcode.auth";

/// `HMAC-SHA256(sk, "apptokens" || adsid || app…)`.
pub fn checksum(sk: &[u8], adsid: &str, apps: &[&str]) -> Result<Vec<u8>> {
    let mut mac = Hmac::<Sha256>::new_from_slice(sk)
        .map_err(|e| Error::msg(format!("invalid HMAC key: {e}")))?;
    mac.update(b"apptokens");
    mac.update(adsid.as_bytes());
    for app in apps {
        mac.update(app.as_bytes());
    }
    Ok(mac.finalize().into_bytes().to_vec())
}

/// `AES-GCM` decrypt of `et`, as `AppleIDAuthSupport` does: the first 3 bytes
/// are AAD, bytes 3..19 the nonce, the last 16 the tag.
pub fn decrypt(encrypted: &[u8], sk: &[u8]) -> Result<Vec<u8>> {
    if encrypted.len() < 19 + 16 {
        return Err(Error::msg("app token payload is too short"));
    }
    let (aad, rest) = encrypted.split_at(3);
    let (nonce_bytes, body) = rest.split_at(16);
    // Grand Slam uses a 16-byte IV; Aes256Gcm's default is 12 bytes.
    type AppleGcm = AesGcm<Aes256, U16>;
    let cipher =
        AppleGcm::new_from_slice(sk).map_err(|e| Error::msg(format!("invalid AES key: {e}")))?;
    let nonce = Nonce::<AppleGcm>::try_from(nonce_bytes)
        .map_err(|e| Error::msg(format!("invalid GCM nonce: {e}")))?;
    cipher
        .decrypt(&nonce, Payload { msg: body, aad })
        .map_err(|_| Error::msg("cannot decrypt app tokens (session key mismatch?)"))
}

#[derive(Debug, Clone)]
pub struct AppToken {
    pub value: String,
    /// Unix seconds.
    pub expiry: i64,
}

/// Fetch app tokens for `apps`.
pub async fn fetch(
    client: &GrandSlamClient,
    login: &LoginData,
    apps: &[&str],
) -> Result<HashMap<String, AppToken>> {
    let checksum = checksum(&login.sk, &login.adsid, apps)?;
    let parameters = plistx::dict_of(|d| {
        d.insert(
            "app".to_owned(),
            Value::from(apps.iter().map(|a| Value::from(*a)).collect::<Vec<_>>()),
        );
        d.insert("c".to_owned(), Value::Data(login.cookie.clone()));
        d.insert("t".to_owned(), Value::from(login.idms_token.clone()));
        d.insert("checksum".to_owned(), Value::Data(checksum));
    });
    let response = client
        .operation("apptokens", &login.adsid, parameters)
        .await?;
    let encrypted = response
        .data("et")
        .ok_or_else(|| Error::msg("apptokens response has no `et`"))?;

    let plaintext = decrypt(encrypted, &login.sk)?;
    let tokens = plistx::expect_dict(plistx::decode(&plaintext)?)?;
    let tokens = tokens
        .dict("t")
        .cloned()
        .ok_or_else(|| Error::msg("app token payload has no `t` dictionary"))?;

    let mut out = HashMap::new();
    for (app, value) in &tokens {
        let Some(dict) = value.as_dictionary() else {
            continue;
        };
        let Some(value) = dict.str("token") else {
            continue;
        };
        // `expiry` is milliseconds since the epoch.
        let expiry = dict.int("expiry").unwrap_or_default() / 1000;
        out.insert(
            app.clone(),
            AppToken {
                value: value.to_owned(),
                expiry,
            },
        );
    }
    Ok(out)
}

/// The developer-services token, with a helpful error when the account has none.
pub async fn xcode_token(client: &GrandSlamClient, login: &LoginData) -> Result<AppToken> {
    let tokens = fetch(client, login, &[XCODE_APP]).await?;
    tokens.into_values().next().ok_or_else(|| {
        Error::msg("Apple did not issue a developer-services token for this Apple ID")
    })
}

pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or_default()
}

pub fn is_expired(token: &AppToken) -> bool {
    token.expiry <= now()
}

/// Convenience: the anisette fetch the ds layer needs for session headers.
pub async fn anisette(client: &GrandSlamClient) -> Result<AnisetteData> {
    AnisetteData::fetch(client.http()).await
}

#[cfg(test)]
mod tests {
    #[test]
    fn apple_token_envelope_accepts_a_16_byte_iv_and_authenticates_its_header() {
        let key = [0x31; 32];
        let iv = [0x42; 16];
        let aad = b"XYZ";
        let plaintext = b"developer-services token payload";
        let mut tag = [0; 16];
        let ciphertext = openssl::symm::encrypt_aead(
            openssl::symm::Cipher::aes_256_gcm(),
            &key,
            Some(&iv),
            aad,
            plaintext,
            &mut tag,
        )
        .unwrap();
        let mut envelope = [aad.as_slice(), &iv, &ciphertext, &tag].concat();
        assert_eq!(super::decrypt(&envelope, &key).unwrap(), plaintext);
        envelope[0] ^= 1;
        assert!(super::decrypt(&envelope, &key).is_err());
    }
}
