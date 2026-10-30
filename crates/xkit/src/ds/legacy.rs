//! The pre-App-Store-Connect developer services API.
//!
//! Action endpoints at `developerservices2.apple.com/services/QH65B2/`, POSTing
//! an XML plist and answering with one. Xcode still uses it to list the teams an
//! Apple ID belongs to, which is how `xtool ds teams` works for a session login.

use plist::{Dictionary, Value};

use crate::gs::anisette::{
    AnisetteData, DeviceInfo, XCODE_APP_INFO, XCODE_VERSION, XCODE_VERSION_KEY,
};
use crate::plistx::{self, DictExt};
use crate::{Error, Result};

const BASE: &str = "https://developerservices2.apple.com/services/QH65B2";

/// Xcode's client id for this service.
const CLIENT_ID: &str = "XABBG36SBA";

/// A developer portal team.
#[derive(Debug, Clone)]
pub struct Team {
    pub id: String,
    pub name: String,
    /// Personal (free) teams cannot create development certificates.
    pub is_free: bool,
}

pub struct LegacyClient {
    http: reqwest::Client,
    device: DeviceInfo,
}

impl LegacyClient {
    pub fn new() -> Result<Self> {
        Ok(Self {
            http: reqwest::Client::new(),
            device: DeviceInfo::load()?,
        })
    }

    /// Teams the session's Apple ID belongs to.
    pub async fn list_teams(&self, adsid: &str, token: &str) -> Result<Vec<Team>> {
        let response = self
            .action(adsid, token, "listTeams", Dictionary::new())
            .await?;
        let teams = response
            .array("teams")
            .ok_or_else(|| Error::msg("listTeams returned no `teams` array"))?;
        Ok(teams
            .iter()
            .filter_map(|value| value.as_dictionary())
            .map(|team| Team {
                id: team.str("teamId").unwrap_or_default().to_owned(),
                name: team.str("name").unwrap_or_default().to_owned(),
                // A free "Personal Team" carries the IS_F membership.
                is_free: team
                    .array("memberships")
                    .is_some_and(|m| m.iter().any(|m| m.as_string() == Some("IS_F"))),
            })
            .collect())
    }

    /// The developer record, used to check enrolment status.
    pub async fn view_developer(&self, adsid: &str, token: &str) -> Result<Dictionary> {
        let response = self
            .action(adsid, token, "viewDeveloper", Dictionary::new())
            .await?;
        response
            .dict("developerInfo")
            .cloned()
            .ok_or_else(|| Error::msg("viewDeveloper returned no developerInfo"))
    }

    async fn action(
        &self,
        adsid: &str,
        token: &str,
        action: &str,
        mut parameters: Dictionary,
    ) -> Result<Dictionary> {
        let anisette = AnisetteData::fetch(&self.http).await?;
        let url = format!("{BASE}/{action}.action?clientId={CLIENT_ID}");

        parameters.insert(
            "requestId".to_owned(),
            Value::from(uuid::Uuid::new_v4().to_string()),
        );
        parameters.insert("clientId".to_owned(), Value::from(CLIENT_ID));
        parameters.insert("protocolVersion".to_owned(), Value::from("QH65B2"));
        parameters.insert(
            "userLocale".to_owned(),
            plistx::dict_with(|l| {
                l.insert("formatString".to_owned(), Value::from("GMT"));
                l.insert("locale".to_owned(), Value::from("en_US"));
                l.insert("timeZone".to_owned(), Value::from("GMT"));
            }),
        );

        let mut builder = self
            .http
            .post(&url)
            .header(reqwest::header::USER_AGENT, "Xcode");
        for (key, value) in [
            ("X-Apple-I-Identity-Id".to_owned(), adsid.to_owned()),
            ("X-Apple-GS-Token".to_owned(), token.to_owned()),
            ("X-Apple-App-Info".to_owned(), XCODE_APP_INFO.to_owned()),
            (XCODE_VERSION_KEY.to_owned(), XCODE_VERSION.to_owned()),
        ] {
            builder = builder.header(key, value);
        }
        for (key, value) in anisette.dictionary() {
            builder = builder.header(key, value);
        }
        for (key, value) in self.device.dictionary() {
            builder = builder.header(key, value);
        }

        let body = plistx::encode_xml(&plistx::dict_with(|d| {
            for (key, value) in parameters {
                d.insert(key, value);
            }
        }))?;
        let response = builder
            .header(reqwest::header::CONTENT_TYPE, "text/x-xml-plist")
            .body(body)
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
        plistx::expect_dict(plistx::decode(&bytes)?)
    }
}

impl Default for LegacyClient {
    fn default() -> Self {
        Self::new().expect("default legacy client")
    }
}
