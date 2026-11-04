//! Personalized developer images: select local Apple assets, check their
//! digests, and obtain a device-bound ticket directly from Apple's TSS.

use std::path::{Component, Path};

use plist::{Dictionary, Value};
use sha2::{Digest, Sha384};

use crate::plistx::{self, DictExt};
use crate::{Error, Result};

pub struct PersonalizedImage {
    pub image: Vec<u8>,
    pub trust_cache: Vec<u8>,
    pub request: Dictionary,
}

fn number(value: &Value) -> Option<u64> {
    value.as_unsigned_integer().or_else(|| {
        let text = value.as_string()?;
        match text.strip_prefix("0x") {
            Some(hex) => u64::from_str_radix(hex, 16).ok(),
            None => text.parse().ok(),
        }
    })
}

fn asset(root: &Path, entry: &Dictionary) -> Result<Vec<u8>> {
    let path = entry
        .dict("Info")
        .and_then(|info| info.str("Path"))
        .ok_or_else(|| Error::msg("developer image manifest has no asset path"))?;
    if Path::new(path)
        .components()
        .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
    {
        return Err(Error::msg(
            "developer image asset path escapes its directory",
        ));
    }
    let root = root.canonicalize()?;
    let file = root.join(path).canonicalize()?;
    if !file.starts_with(&root) {
        return Err(Error::msg(
            "developer image asset symlink escapes its directory",
        ));
    }
    let bytes = std::fs::read(&file)?;
    let digest = entry
        .data("Digest")
        .ok_or_else(|| Error::msg("developer image asset has no digest"))?;
    if Sha384::digest(&bytes).as_slice() != digest {
        return Err(Error::msg(format!(
            "developer image digest mismatch: {}",
            file.display()
        )));
    }
    Ok(bytes)
}

/// Select the board/chip identity from a local Restore directory. The ticket
/// request contains device identifiers and a nonce; it carries no Apple ID.
pub fn prepare(
    root: &Path,
    ids: &Dictionary,
    ecid: u64,
    nonce: Vec<u8>,
) -> Result<PersonalizedImage> {
    let build = Value::from_file(root.join("BuildManifest.plist"))?;
    let build = plistx::expect_dict(build)?;
    let board = ids
        .get("BoardId")
        .and_then(number)
        .ok_or_else(|| Error::msg("device returned no BoardId"))?;
    let chip = ids
        .get("ChipID")
        .and_then(number)
        .ok_or_else(|| Error::msg("device returned no ChipID"))?;
    let identity = build
        .array("BuildIdentities")
        .unwrap_or(&[])
        .iter()
        .filter_map(Value::as_dictionary)
        .find(|id| {
            id.get("ApBoardID").and_then(number) == Some(board)
                && id.get("ApChipID").and_then(number) == Some(chip)
        })
        .ok_or_else(|| {
            Error::msg(format!(
                "developer image has no identity for board {board:#x}, chip {chip:#x}"
            ))
        })?;
    let manifest = identity
        .dict("Manifest")
        .ok_or_else(|| Error::msg("build identity has no Manifest"))?;
    let image_entry = manifest
        .dict("PersonalizedDMG")
        .ok_or_else(|| Error::msg("build identity has no PersonalizedDMG"))?;
    let trust_entry = manifest
        .dict("LoadableTrustCache")
        .ok_or_else(|| Error::msg("build identity has no LoadableTrustCache"))?;
    let image = asset(root, image_entry)?;
    let trust_cache = asset(root, trust_entry)?;
    let mut request = plistx::dict_of(|d| {
        d.insert("@HostPlatformInfo".into(), Value::from("mac"));
        d.insert("@VersionInfo".into(), Value::from("libauthinstall-973.0.1"));
        d.insert(
            "@UUID".into(),
            Value::from(uuid::Uuid::new_v4().to_string().to_uppercase()),
        );
        d.insert("@ApImg4Ticket".into(), Value::Boolean(true));
        d.insert("@BBTicket".into(), Value::Boolean(true));
        d.insert("ApBoardID".into(), Value::from(board));
        d.insert("ApChipID".into(), Value::from(chip));
        d.insert("ApECID".into(), Value::from(ecid));
        d.insert("ApNonce".into(), Value::Data(nonce));
        d.insert("ApProductionMode".into(), Value::Boolean(true));
        d.insert("ApSecurityDomain".into(), Value::from(1u64));
        d.insert("ApSecurityMode".into(), Value::Boolean(true));
        d.insert("SepNonce".into(), Value::Data(vec![0; 20]));
        d.insert("UID_MODE".into(), Value::Boolean(false));
    });
    request.extend(
        ids.iter()
            .filter(|(k, _)| k.starts_with("Ap,"))
            .map(|(k, v)| (k.clone(), v.clone())),
    );
    for (name, value) in manifest {
        let Some(entry) = value.as_dictionary() else {
            continue;
        };
        if entry.get("Trusted").and_then(Value::as_boolean) != Some(true) {
            continue;
        }
        let Some(info) = entry.dict("Info") else {
            continue;
        };
        let mut item = entry.clone();
        item.remove("Info");
        let rules = info
            .array("RestoreRequestRules")
            .or_else(|| trust_entry.dict("Info")?.array("RestoreRequestRules"));
        apply_rules(&mut item, rules.unwrap_or(&[]));
        if !item.contains_key("Digest") {
            item.insert("Digest".into(), Value::Data(Vec::new()));
        }
        request.insert(name.clone(), Value::Dictionary(item));
    }
    Ok(PersonalizedImage {
        image,
        trust_cache,
        request,
    })
}

fn apply_rules(entry: &mut Dictionary, rules: &[Value]) {
    for rule in rules.iter().filter_map(Value::as_dictionary) {
        let Some(conditions) = rule.dict("Conditions") else {
            continue;
        };
        if !conditions.iter().all(|(key, value)| {
            matches!(
                key.as_str(),
                "ApRawProductionMode"
                    | "ApCurrentProductionMode"
                    | "ApRawSecurityMode"
                    | "ApRequiresImage4"
            ) && value.as_boolean() == Some(true)
        }) {
            continue;
        }
        if let Some(actions) = rule.dict("Actions") {
            for (key, value) in actions {
                if value.as_unsigned_integer() != Some(255) {
                    entry.insert(key.clone(), value.clone());
                }
            }
        }
    }
}

pub async fn ticket(request: Dictionary) -> Result<Vec<u8>> {
    let body = plistx::encode_xml(&Value::Dictionary(request))?;
    let response = crate::tls::apple()?
        .build()?
        .post("https://gs.apple.com/TSS/controller?action=2")
        .header("Content-Type", "text/xml; charset=utf-8")
        .header("User-Agent", "InetURL/1.0")
        .header("Cache-Control", "no-cache")
        .body(body)
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await?;
    let marker = b"REQUEST_STRING=";
    let start = response
        .windows(marker.len())
        .position(|w| w == marker)
        .ok_or_else(|| {
            Error::msg(format!(
                "Apple TSS refused the developer image: {}",
                String::from_utf8_lossy(&response)
            ))
        })?;
    let prefix = String::from_utf8_lossy(&response[..start]);
    if !prefix.split('&').any(|part| part == "STATUS=0") {
        return Err(Error::msg(format!(
            "Apple TSS refused the developer image: {prefix}"
        )));
    }
    let reply = plistx::expect_dict(plistx::decode(&response[start + marker.len()..])?)?;
    reply
        .data("ApImg4Ticket")
        .filter(|v| !v.is_empty())
        .map(<[u8]>::to_vec)
        .ok_or_else(|| Error::msg("Apple TSS returned no developer image ticket"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn developer_assets_must_match_the_manifest_and_stay_inside_its_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("image.dmg"), b"Apple image fixture").unwrap();
        let entry = plistx::dict_of(|d| {
            d.insert(
                "Info".into(),
                plistx::dict_with(|info| {
                    info.insert("Path".into(), Value::from("image.dmg"));
                }),
            );
            d.insert(
                "Digest".into(),
                Value::Data(Sha384::digest(b"Apple image fixture").to_vec()),
            );
        });
        assert_eq!(asset(dir.path(), &entry).unwrap(), b"Apple image fixture");
        std::fs::write(dir.path().join("image.dmg"), b"modified image").unwrap();
        assert!(asset(dir.path(), &entry)
            .unwrap_err()
            .to_string()
            .contains("digest mismatch"));
        let mut outside = entry;
        outside
            .get_mut("Info")
            .unwrap()
            .as_dictionary_mut()
            .unwrap()
            .insert("Path".into(), Value::from("../outside.dmg"));
        assert!(asset(dir.path(), &outside)
            .unwrap_err()
            .to_string()
            .contains("escapes"));
    }

    #[test]
    fn personalization_rules_apply_only_when_the_conditions_match() {
        let rules = Value::Array(vec![
            plistx::dict_with(|rule| {
                rule.insert(
                    "Conditions".into(),
                    plistx::dict_with(|d| {
                        d.insert("ApRequiresImage4".into(), Value::Boolean(true));
                        d.insert("ApCurrentProductionMode".into(), Value::Boolean(true));
                    }),
                );
                rule.insert(
                    "Actions".into(),
                    plistx::dict_with(|d| {
                        d.insert("EPRO".into(), Value::Boolean(true));
                    }),
                );
            }),
            plistx::dict_with(|rule| {
                rule.insert(
                    "Conditions".into(),
                    plistx::dict_with(|d| {
                        d.insert("ApRawSecurityMode".into(), Value::Boolean(false));
                    }),
                );
                rule.insert(
                    "Actions".into(),
                    plistx::dict_with(|d| {
                        d.insert("ESEC".into(), Value::Boolean(false));
                    }),
                );
            }),
        ]);
        let mut entry = Dictionary::new();
        apply_rules(&mut entry, rules.as_array().unwrap());
        assert_eq!(entry.get("EPRO").and_then(Value::as_boolean), Some(true));
        assert!(!entry.contains_key("ESEC"));
    }
}
