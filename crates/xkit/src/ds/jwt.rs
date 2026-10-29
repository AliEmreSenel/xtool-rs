//! ES256 JSON Web Tokens, as the App Store Connect API requires them.
//!
//! The header carries `kid` (the key id), the payload carries `iss` (the issuer
//! id), `exp`, `iat`, `aud` (`appstoreconnect-v1`) and optionally the team id.
//! Signatures are the raw 64-byte `r‖s` form, base64url-encoded without padding.

use base64::Engine as _;
use p256::ecdsa::signature::{Signer, Verifier};
use p256::ecdsa::{Signature, SigningKey};
use p256::pkcs8::DecodePrivateKey;
use serde::{Deserialize, Serialize};

use crate::{Error, Result};

/// The App Store Connect audience.
pub const AUDIENCE: &str = "appstoreconnect-v1";

/// Default token lifetime: Apple accepts up to ~20 minutes.
pub const DEFAULT_TTL: u64 = 540;

const URL_SAFE: base64::engine::general_purpose::GeneralPurpose =
    base64::engine::general_purpose::URL_SAFE_NO_PAD;

pub struct JwtSigner {
    key: SigningKey,
    key_id: String,
    issuer_id: String,
}

impl JwtSigner {
    /// Load a PKCS#8 ECDSA P-256 key (Apple's `AuthKey_<id>.p8` files).
    pub fn from_pem(pem: &str, key_id: &str, issuer_id: &str) -> Result<Self> {
        Ok(Self {
            key: SigningKey::from_pkcs8_pem(pem)
                .map_err(|e| Error::msg(format!("not a usable P-256 API key: {e}")))?,
            key_id: key_id.to_owned(),
            issuer_id: issuer_id.to_owned(),
        })
    }

    /// A signed token for `audience`, valid for `ttl` seconds.
    pub fn token(&self, audience: &str, ttl: u64) -> Result<String> {
        let issued_at = now();
        let header = serde_json::to_vec(&Header {
            alg: "ES256",
            kid: &self.key_id,
            typ: "JWT",
        })?;
        let payload = serde_json::to_vec(&Claims {
            iss: &self.issuer_id,
            kid: &self.key_id,
            exp: issued_at + ttl as i64,
            iat: issued_at,
            aud: audience,
        })?;

        let signing_input = format!(
            "{}.{}",
            URL_SAFE.encode(&header),
            URL_SAFE.encode(&payload)
        );
        let signature: Signature = self.key.sign(signing_input.as_bytes());
        Ok(format!(
            "{signing_input}.{}",
            URL_SAFE.encode(signature.to_bytes())
        ))
    }

    /// Verify a token this key signed and return its claims. Used by tests and
    /// by `xtool auth status --verify`.
    pub fn verify(&self, token: &str) -> Result<ClaimsOwned> {
        let (input, signature) = split(token)?;
        let raw = URL_SAFE
            .decode(signature)
            .map_err(|e| Error::msg(format!("signature is not base64url: {e}")))?;
        let signature = Signature::from_slice(&raw)
            .map_err(|e| Error::msg(format!("invalid signature: {e}")))?;
        self.key
            .verifying_key()
            .verify(input.as_bytes(), &signature)
            .map_err(|_| Error::msg("JWT signature did not verify"))?;
        let claims = ClaimsOwned::decode(input)?;
        if claims.exp <= now() {
            return Err(Error::msg("JWT is expired"));
        }
        Ok(claims)
    }
}

fn split(token: &str) -> Result<(&str, &str)> {
    let mut parts = token.split('.');
    let (header, payload, signature) = (parts.next(), parts.next(), parts.next());
    match (header, payload, signature) {
        (Some(_), Some(_), Some(signature)) if parts.next().is_none() => {
            Ok((&token[..token.rfind('.').unwrap_or(0)], signature))
        }
        _ => Err(Error::msg("not a JWT (expected header.payload.signature)")),
    }
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or_default()
}

#[derive(Serialize)]
struct Header<'a> {
    alg: &'static str,
    kid: &'a str,
    typ: &'static str,
}

#[derive(Serialize)]
struct Claims<'a> {
    iss: &'a str,
    kid: &'a str,
    exp: i64,
    iat: i64,
    aud: &'a str,
}

/// The payload of a verified token.
#[derive(Debug, Clone, Deserialize)]
pub struct ClaimsOwned {
    pub iss: String,
    pub kid: String,
    pub exp: i64,
    pub iat: i64,
    pub aud: String,
}

impl ClaimsOwned {
    fn decode(signing_input: &str) -> Result<Self> {
        let payload = signing_input
            .split('.')
            .nth(1)
            .ok_or_else(|| Error::msg("JWT has no payload"))?;
        let bytes = URL_SAFE
            .decode(payload)
            .map_err(|e| Error::msg(format!("payload is not base64url: {e}")))?;
        Ok(serde_json::from_slice(&bytes)?)
    }
}
