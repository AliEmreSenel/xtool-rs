//! Apple developer services.
//!
//! Two authentication modes, sharing one client:
//!
//! - **API key** — an App Store Connect API key (`.p8`). Requests go to
//!   `api.appstoreconnect.apple.com` with an ES256 JWT ([`jwt`]).
//! - **Xcode session** — the token Grand Slam issues for
//!   `com.apple.gs.xcode.auth` after `xtool auth login`. The same resource
//!   paths are served by the legacy `developerservices2.apple.com` endpoint
//!   over the protocol Xcode's own tooling uses (see [`asc`]): reads and
//!   writes tunnelled through `POST`, the team id carried in every request.
//!
//! [`LegacyClient`] is the pre-App-Store-Connect action API (`listTeams`,
//! `viewDeveloper`, the app-group actions), used for teams, free-team status
//! and the app-group entities the public API has no route for.

pub mod asc;
pub mod jwt;
pub mod legacy;

pub use asc::{
    AscBundleId, AscCapability, AscCertificate, AscClient, AscDevice, AscProfile, CapabilitySetting,
};
pub use jwt::JwtSigner;
pub use legacy::{AppGroup, LegacyClient, Team};

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::paths;
use crate::{Error, Result};

/// The portal can send gzip even without Accept-Encoding. Session requests
/// also advertise deflate, so decode both before parsing JSON or a plist.
pub(crate) fn decode_response_body(encoding: &str, bytes: &[u8]) -> Result<Vec<u8>> {
    use std::io::Read;
    const LIMIT: u64 = 16 * 1024 * 1024;
    let decoder: Box<dyn Read + '_> = match encoding.trim().to_ascii_lowercase().as_str() {
        "" | "identity" => Box::new(bytes),
        "gzip" => Box::new(flate2::read::GzDecoder::new(bytes)),
        "deflate" => Box::new(flate2::read::ZlibDecoder::new(bytes)),
        other => {
            return Err(Error::msg(format!(
                "unsupported developer response encoding: {other}"
            )))
        }
    };
    let mut output = Vec::new();
    decoder.take(LIMIT + 1).read_to_end(&mut output)?;
    if output.len() as u64 > LIMIT {
        return Err(Error::msg(
            "developer response exceeds 16 MiB after decompression",
        ));
    }
    Ok(output)
}

/// Credentials for developer services, stored at `$XTOOL_HOME/auth.json` (0600).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "kebab-case")]
pub enum AuthToken {
    /// An App Store Connect API key.
    Key {
        #[serde(rename = "keyId")]
        key_id: String,
        #[serde(rename = "issuerId")]
        issuer_id: String,
        #[serde(rename = "privateKeyPem")]
        private_key_pem: String,
        #[serde(default, rename = "teamId")]
        team_id: Option<String>,
    },
    /// An Xcode/Grand Slam session token.
    XcodeSession {
        #[serde(rename = "appleId")]
        apple_id: String,
        adsid: String,
        token: String,
        /// Unix seconds.
        expiry: i64,
        #[serde(default, rename = "teamId")]
        team_id: Option<String>,
    },
}

impl AuthToken {
    pub fn key(
        key_id: impl Into<String>,
        issuer_id: impl Into<String>,
        private_key_pem: impl Into<String>,
    ) -> Self {
        Self::Key {
            key_id: key_id.into(),
            issuer_id: issuer_id.into(),
            private_key_pem: private_key_pem.into(),
            team_id: None,
        }
    }

    pub fn xcode_session(
        apple_id: impl Into<String>,
        adsid: impl Into<String>,
        token: impl Into<String>,
        expiry: i64,
    ) -> Self {
        Self::XcodeSession {
            apple_id: apple_id.into(),
            adsid: adsid.into(),
            token: token.into(),
            expiry,
            team_id: None,
        }
    }

    pub fn load() -> Result<Option<Self>> {
        let path = paths::auth_token_path()?;
        match std::fs::read(&path) {
            Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub fn save(&self) -> Result<PathBuf> {
        let path = paths::auth_token_path()?;
        paths::write_atomic_private(&path, &serde_json::to_vec_pretty(self)?)?;
        Ok(path)
    }

    pub fn delete() -> Result<()> {
        let path = paths::auth_token_path()?;
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    /// Requires credentials to be present, with a message that says how to get them.
    pub fn require() -> Result<Self> {
        Self::load()?.ok_or_else(|| {
            Error::msg(
                "no developer credentials. Run `xtool auth login --apple-id <id>`, or \
                 `xtool auth login --key <key.p8> --issuer <issuer>`.",
            )
        })
    }

    pub fn team_id(&self) -> Option<&str> {
        match self {
            Self::Key { team_id, .. } | Self::XcodeSession { team_id, .. } => team_id.as_deref(),
        }
    }

    /// A stable id for the token's identity, used to namespace bundle ids.
    /// Mirrors upstream: an API key is namespaced by its issuer, an Xcode
    /// session by its team.
    pub fn identity_id(&self) -> String {
        match self {
            Self::Key { issuer_id, .. } => issuer_id.clone(),
            Self::XcodeSession { team_id, adsid, .. } => {
                team_id.clone().unwrap_or_else(|| adsid.clone())
            }
        }
    }

    pub fn set_team_id(&mut self, team_id: &str) {
        match self {
            Self::Key { team_id: t, .. } | Self::XcodeSession { team_id: t, .. } => {
                *t = Some(team_id.to_owned())
            }
        }
    }

    /// The session token's expiry; API keys expire per-request and report `false`.
    pub fn is_expired(&self) -> bool {
        let expiry = match self {
            Self::Key { .. } => return false,
            Self::XcodeSession { expiry, .. } => *expiry,
        };
        expiry <= crate::gs::apptokens::now()
    }

    pub fn describe(&self) -> String {
        match self {
            Self::Key {
                key_id,
                issuer_id,
                team_id,
                ..
            } => format!(
                "App Store Connect API key {key_id} (issuer {issuer_id}){}",
                team_id
                    .as_deref()
                    .map(|t| format!(" team {t}"))
                    .unwrap_or_default()
            ),
            Self::XcodeSession {
                apple_id,
                team_id,
                expiry,
                ..
            } => format!(
                "Xcode session for {apple_id}{} (expires {})",
                team_id
                    .as_deref()
                    .map(|t| format!(" team {t}"))
                    .unwrap_or_default(),
                chrono::DateTime::from_timestamp(*expiry, 0)
                    .map(|d| d.to_rfc3339())
                    .unwrap_or_else(|| expiry.to_string()),
            ),
        }
    }
}

#[cfg(test)]
mod response_tests {
    #[test]
    fn portal_compression_is_decoded_before_parsing() {
        // Independent fixtures produced by Python's gzip/zlib encoders.
        let expected = br#"{"data":[]}"#;
        for (encoding, fixture) in [
            (
                "gzip",
                "1f8b08000000000002ffab564a492c4954b28a8ead05009464b25e0b000000",
            ),
            ("deflate", "789cab564a492c4954b28a8ead0500168003c9"),
        ] {
            let bytes = hex::decode(fixture).unwrap();
            assert_eq!(
                super::decode_response_body(encoding, &bytes).unwrap(),
                expected
            );
            assert!(super::decode_response_body(encoding, &bytes[..8]).is_err());
        }
    }
}
