//! The pre-App-Store-Connect developer services API.
//!
//! Action endpoints at `developerservices2.apple.com/services/QH65B2/`, POSTing
//! an XML plist and answering with one. Xcode still uses it to list the teams an
//! Apple ID belongs to, which is how `xtool ds teams` works for a session login.

use plist::{Dictionary, Value};

use crate::gs::anisette::{AnisetteData, XCODE_APP_INFO, XCODE_VERSION, XCODE_VERSION_KEY};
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

/// An app-group entity: the portal's record of a shared container.
#[derive(Debug, Clone)]
pub struct AppGroup {
    /// The portal's record id, the value `assignApplicationGroupToAppId` takes.
    pub id: String,
    pub name: String,
    /// The identifier the entitlement names.
    pub group_id: String,
}

pub struct LegacyClient {
    http: reqwest::Client,
}

impl LegacyClient {
    pub fn new() -> Result<Self> {
        Ok(Self {
            http: reqwest::Client::builder()
                .http1_only()
                .connect_timeout(std::time::Duration::from_secs(15))
                .timeout(std::time::Duration::from_secs(60))
                .build()?,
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
            .map(team_of)
            .collect())
    }

    /// The developer record, used to check enrolment status.
    pub async fn view_developer(&self, adsid: &str, token: &str) -> Result<Dictionary> {
        let response = self
            .action(adsid, token, "viewDeveloper", Dictionary::new())
            .await?;
        response
            .dict("developer")
            .cloned()
            .ok_or_else(|| Error::msg("viewDeveloper returned no developer"))
    }

    // ---- app groups ----

    /// The team's app-group entities.
    pub async fn app_groups(
        &self,
        adsid: &str,
        token: &str,
        team_id: &str,
    ) -> Result<Vec<AppGroup>> {
        let response = self
            .action(
                adsid,
                token,
                "ios/listApplicationGroups",
                group_params(team_id),
            )
            .await?;
        Ok(response
            .array("applicationGroupList")
            .unwrap_or_default()
            .iter()
            .filter_map(Value::as_dictionary)
            .map(app_group_of)
            .collect())
    }

    /// Register a new app-group entity.
    pub async fn add_app_group(
        &self,
        adsid: &str,
        token: &str,
        team_id: &str,
        name: &str,
        group_id: &str,
    ) -> Result<AppGroup> {
        let mut parameters = group_params(team_id);
        parameters.insert("name".to_owned(), Value::from(name));
        parameters.insert("identifier".to_owned(), Value::from(group_id));
        let response = self
            .action(adsid, token, "ios/addApplicationGroup", parameters)
            .await?;
        response
            .dict("applicationGroup")
            .map(app_group_of)
            .ok_or_else(|| Error::msg("addApplicationGroup returned no applicationGroup"))
    }

    /// Replace the groups assigned to an App ID.
    pub async fn assign_app_groups(
        &self,
        adsid: &str,
        token: &str,
        team_id: &str,
        app_id_id: &str,
        group_ids: &[&str],
    ) -> Result<()> {
        let mut parameters = group_params(team_id);
        parameters.insert("appIdId".to_owned(), Value::from(app_id_id));
        parameters.insert(
            "applicationGroups".to_owned(),
            Value::Array(group_ids.iter().map(|id| Value::from(*id)).collect()),
        );
        self.action(
            adsid,
            token,
            "ios/assignApplicationGroupToAppId",
            parameters,
        )
        .await?;
        Ok(())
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
            Value::Array(vec![Value::from("en_US")]),
        );

        let mut builder = self
            .http
            .post(&url)
            .header(reqwest::header::ACCEPT, "text/x-xml-plist")
            .header(reqwest::header::ACCEPT_LANGUAGE, "en-US")
            .header(reqwest::header::USER_AGENT, "Xcode");
        for (key, value) in [
            ("X-Apple-I-Identity-Id".to_owned(), adsid.to_owned()),
            ("X-Apple-GS-Token".to_owned(), token.to_owned()),
            ("X-Apple-App-Info".to_owned(), XCODE_APP_INFO.to_owned()),
            (XCODE_VERSION_KEY.to_owned(), XCODE_VERSION.to_owned()),
        ] {
            builder = builder.header(key, value);
        }
        // reqwest's builder appends: a second identity here puts two device
        // ids and two client-infos in every portal request.
        for (key, value) in anisette.dictionary() {
            builder = builder.header(key, value);
        }

        let body = plistx::encode_xml(&plistx::dict_with(|d| {
            for (key, value) in parameters {
                d.insert(key, value);
            }
        }))
        .map_err(|e| Error::msg(format!("cannot encode the request: {e}")))?;
        let response = builder
            .header(reqwest::header::CONTENT_TYPE, "text/x-xml-plist")
            .body(body)
            .send()
            .await?;
        let status = response.status();
        let encoding = response
            .headers()
            .get(reqwest::header::CONTENT_ENCODING)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        let bytes = super::decode_response_body(&encoding, &response.bytes().await?)?;
        if !status.is_success() {
            return Err(Error::Api {
                status: status.as_u16(),
                url,
                body: String::from_utf8_lossy(&bytes).into_owned(),
            });
        }
        let value = plistx::decode(&bytes)?;
        let dict = plistx::expect_dict(value)?;
        check_result(&dict)?;
        Ok(dict)
    }
}

/// One team from a `listTeams` record.
fn team_of(team: &Dictionary) -> Team {
    let is_free = !team
        .array("memberships")
        .map(|memberships| {
            memberships
                .iter()
                .filter_map(Value::as_dictionary)
                .any(|membership| {
                    membership.str("platform") == Some("ios")
                        && membership
                            .str("name")
                            .is_some_and(|name| name.contains("Apple Developer Program"))
                })
        })
        .unwrap_or(false);
    Team {
        id: team.str("teamId").unwrap_or_default().to_owned(),
        name: team.str("name").unwrap_or_default().to_owned(),
        is_free,
    }
}

/// The parameters every app-group action carries. iOS has no sub-platform,
/// which the legacy API spells `true`, and every action states the platform
/// twice — `DTDK_Platform` in the body, `ios/` in the action name.
fn group_params(team_id: &str) -> Dictionary {
    plistx::dict_of(|p| {
        p.insert("teamId".to_owned(), Value::from(team_id));
        p.insert("DTDK_Platform".to_owned(), Value::from("ios"));
        p.insert("subPlatform".to_owned(), Value::from(true));
    })
}

/// One app-group record. The portal's id rides under `applicationGroup`; the
/// entitlement names the `identifier`.
fn app_group_of(group: &Dictionary) -> AppGroup {
    AppGroup {
        id: group.str("applicationGroup").unwrap_or_default().to_owned(),
        name: group.str("name").unwrap_or_default().to_owned(),
        group_id: group.str("identifier").unwrap_or_default().to_owned(),
    }
}

/// The service answers every action with a `resultCode`; a non-zero one carries
/// the reason and no payload. The number arrives as an integer or as a string,
/// and older replies omit the key entirely — there the payload is the answer.
fn check_result(response: &Dictionary) -> Result<()> {
    let code = match response.get("resultCode") {
        Some(value @ Value::Integer(_)) => value.as_signed_integer(),
        Some(Value::String(code)) => code.parse().ok(),
        Some(_) => None,
        None => return Ok(()),
    };
    let Some(code) = code else {
        return Err(Error::msg(format!(
            "developer services answered an unreadable resultCode: {}",
            plistx::summarize(&response["resultCode"])
        )));
    };
    if code == 0 {
        return Ok(());
    }
    let reason = response
        .str("userString")
        .or_else(|| response.str("resultString"))
        .unwrap_or("unknown error");
    Err(Error::msg(format!("developer services: {reason} ({code})")))
}

impl Default for LegacyClient {
    fn default() -> Self {
        Self::new().expect("default legacy client")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plistx::dict_of;

    fn membership(name: &str, platform: &str) -> Value {
        Value::Dictionary(dict_of(|m| {
            m.insert("name".into(), Value::from(name));
            m.insert("platform".into(), Value::from(platform));
        }))
    }

    #[test]
    fn a_personal_team_has_no_paid_membership_on_ios() {
        let paid = dict_of(|t| {
            t.insert("teamId".into(), Value::from("TEAMID1234"));
            t.insert("name".into(), Value::from("Ada Lovelace"));
            t.insert(
                "memberships".into(),
                Value::Array(vec![
                    membership("Member", "ios"),
                    membership("Apple Developer Program", "ios"),
                ]),
            );
        });
        assert!(!team_of(&paid).is_free, "an enrolled team is not personal");

        let free = dict_of(|t| {
            t.insert("teamId".into(), Value::from("TEAM5678"));
            t.insert("name".into(), Value::from("Ada Lovelace (Personal Team)"));
            t.insert(
                "memberships".into(),
                Value::Array(vec![membership("Member", "ios")]),
            );
        });
        let team = team_of(&free);
        assert!(team.is_free, "no Apple Developer Program: a personal team");
        assert_eq!(team.id, "TEAM5678");

        // A paid membership for another platform does not enrol the team on iOS.
        let other = dict_of(|t| {
            t.insert("teamId".into(), Value::from("TEAM9"));
            t.insert("name".into(), Value::from("Ada"));
            t.insert(
                "memberships".into(),
                Value::Array(vec![membership("Apple Developer Program", "mac")]),
            );
        });
        assert!(team_of(&other).is_free, "the test is per platform");
    }

    #[test]
    fn a_nonzero_result_code_carries_the_reason() {
        assert!(
            check_result(&dict_of(|_| {})).is_ok(),
            "no code: the payload is the answer"
        );
        assert!(check_result(&dict_of(|d| {
            d.insert("resultCode".into(), Value::from(0i64));
        }))
        .is_ok());
        // The service stringifies the code as readily as it sends an integer.
        assert!(check_result(&dict_of(|d| {
            d.insert("resultCode".into(), Value::from("0"));
        }))
        .is_ok());

        let error = check_result(&dict_of(|d| {
            d.insert("resultCode".into(), Value::from(611i64));
            d.insert("resultString".into(), Value::from("An error occurred"));
            d.insert(
                "userString".into(),
                Value::from("You have no permission to access this resource"),
            );
        }))
        .unwrap_err()
        .to_string();
        assert_eq!(
            error, "developer services: You have no permission to access this resource (611)",
            "the user-facing reason wins over the technical one"
        );
    }
}
