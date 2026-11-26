//! App Shortcuts phrase models: what Xcode's App Intents training step
//! writes beside the metadata, so Siri and Spotlight recognise the phrases
//! an app's `AppShortcutsProvider` declares.
//!
//! A model is an SSUv1 FlatBuffer holding each shortcut's phrases - with
//! the app's name in place of `${applicationName}`, and the "hey Siri"
//! forms - and the negative examples that keep the app from answering
//! phrases that only name it. It is stored as LZFSE, as one uncompressed
//! block. Ported from sweetpad's reimplementation
//! (<https://github.com/sweetpad-dev/sweetpad>, MIT), whose content is
//! checked against Xcode's model for the same app; the English negative
//! examples are sweetpad's capture of Xcode's.

use std::fmt::Write as _;
use std::path::Path;

use flatbuffers::{FlatBufferBuilder, TableFinishedWIPOffset, WIPOffset};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

type Table = WIPOffset<TableFinishedWIPOffset>;

/// How a locale's phrases are said: the prefixes a phrase takes, and the
/// phrases that only name the app.
#[derive(Clone, Deserialize)]
pub struct Expansions {
    pub prefixes: Vec<String>,
    pub negatives: Vec<String>,
}

impl Expansions {
    pub fn english() -> Result<Self, String> {
        Ok(Self {
            prefixes: vec![String::new(), "hey Siri ".into(), "Siri ".into()],
            negatives: serde_json::from_str(include_str!("negatives.json"))
                .map_err(|e| e.to_string())?,
        })
    }
}

#[derive(Serialize)]
struct Intent {
    identifier: String,
    title: String,
    utterances: Vec<String>,
}

/// One locale's model: each shortcut's phrases, and the negatives.
#[derive(Serialize)]
pub struct LanguageModel {
    pub locale: String,
    intents: Vec<Intent>,
    negatives: Vec<String>,
}

impl LanguageModel {
    pub fn new(
        locale: &str,
        app: &str,
        metadata: &Value,
        expansions: &Expansions,
    ) -> Result<Self, String> {
        let mut intents = Vec::new();
        for (index, shortcut) in metadata["autoShortcuts"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            let action = shortcut["actionIdentifier"]
                .as_str()
                .ok_or("shortcut has no action identifier")?;
            let mut utterances = Vec::new();
            for phrase in shortcut["phraseTemplates"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|p| p["key"].as_str())
            {
                for prefix in &expansions.prefixes {
                    utterances.push(format!(
                        "{prefix}{}",
                        phrase.replace("${applicationName}", app)
                    ));
                }
            }
            intents.push(Intent {
                identifier: format!("{action}_{index}"),
                title: metadata["actions"][action]["title"]["key"]
                    .as_str()
                    .or_else(|| shortcut["shortTitle"]["key"].as_str())
                    .unwrap_or(action)
                    .into(),
                utterances,
            });
        }
        Ok(Self {
            locale: locale.into(),
            intents,
            negatives: expansions
                .negatives
                .iter()
                .map(|p| p.replace("${applicationName}", app))
                .collect(),
        })
    }
}

/// Write `language`'s model into `directory`: `nlu.lzfse`, and the
/// `<fingerprint>.version` marker beside it.
pub fn write(directory: &Path, bundle: &str, language: &LanguageModel) -> Result<(), String> {
    let (model, fingerprint) = model(bundle, language)?;
    // An LZFSE stream of one uncompressed block: `bvx-`, its length, the
    // bytes, and the end-of-stream mark.
    let mut frame = b"bvx-".to_vec();
    frame.extend(
        u32::try_from(model.len())
            .map_err(|e| e.to_string())?
            .to_le_bytes(),
    );
    frame.extend(model);
    frame.extend(b"bvx$");
    std::fs::create_dir_all(directory).map_err(|e| format!("{}: {e}", directory.display()))?;
    for entry in std::fs::read_dir(directory).map_err(|e| e.to_string())? {
        let path = entry.map_err(|e| e.to_string())?.path();
        if path.extension().is_some_and(|e| e == "version")
            && path.file_stem().is_none_or(|s| s != fingerprint.as_str())
        {
            std::fs::remove_file(path).map_err(|e| e.to_string())?;
        }
    }
    write_if_changed(&directory.join("nlu.lzfse"), &frame)?;
    write_if_changed(&directory.join(format!("{fingerprint}.version")), &[0])
}

fn write_if_changed(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if std::fs::read(path).is_ok_and(|previous| previous == bytes) {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    std::fs::write(path, bytes).map_err(|e| format!("{}: {e}", path.display()))
}

fn utterance(builder: &mut FlatBufferBuilder<'_>, text: &str) -> Table {
    let text = builder.create_string(text);
    let start = builder.start_table();
    builder.push_slot_always(4, text);
    let payload = builder.end_table(start);
    let start = builder.start_table();
    builder.push_slot(4, true, false);
    builder.push_slot_always(6, payload);
    builder.end_table(start)
}

/// The model's FlatBuffer, and the fingerprint that changes with its
/// phrases.
fn model(bundle: &str, language: &LanguageModel) -> Result<(Vec<u8>, String), String> {
    let content = serde_json::to_vec(&(bundle, language)).map_err(|e| e.to_string())?;
    let mut fingerprint = String::with_capacity(32);
    for byte in &Sha256::digest(&content)[..16] {
        let _ = write!(fingerprint, "{byte:02x}");
    }
    let mut builder = FlatBufferBuilder::new();
    let mut intents = Vec::new();
    for intent in &language.intents {
        let utterances = intent
            .utterances
            .iter()
            .map(|p| utterance(&mut builder, p))
            .collect::<Vec<_>>();
        let utterances = builder.create_vector(&utterances);
        let id = builder.create_string(&intent.identifier);
        let empty = builder.create_string("");
        let start = builder.start_table();
        builder.push_slot_always(4, id);
        builder.push_slot_always(6, empty);
        builder.push_slot_always(8, utterances);
        intents.push(builder.end_table(start));
    }
    let negatives = language
        .negatives
        .iter()
        .map(|p| utterance(&mut builder, p))
        .collect::<Vec<_>>();
    let negatives = builder.create_vector(&negatives);
    let intents = builder.create_vector(&intents);
    let bundle = builder.create_string(bundle);
    let start = builder.start_table();
    builder.push_slot_always(4, bundle);
    builder.push_slot_always(6, intents);
    builder.push_slot_always(8, negatives);
    let application = builder.end_table(start);
    let applications = builder.create_vector(&[application]);
    let start = builder.start_table();
    builder.push_slot_always(6, applications);
    let group = builder.end_table(start);
    let groups = builder.create_vector(&[group]);
    let locale = builder.create_string(&language.locale);
    let fingerprint_string = builder.create_string(&fingerprint);
    let empty = builder.create_string("");
    let version = builder.create_string("1.0");
    let start = builder.start_table();
    builder.push_slot_always(4, fingerprint_string);
    builder.push_slot_always(8, empty);
    builder.push_slot_always(10, version);
    let version = builder.end_table(start);
    let start = builder.start_table();
    builder.push_slot(4, 1_u16, 0);
    builder.push_slot_always(6, version);
    builder.push_slot_always(8, locale);
    builder.push_slot_always(10, groups);
    let root = builder.end_table(start);
    builder.finish(root, None);
    Ok((builder.finished_data().to_vec(), fingerprint))
}

/// What a model holds: its locale and app, each intent's phrases and the
/// negative examples, phrases sorted.
#[cfg(test)]
#[derive(Debug, PartialEq, Eq)]
pub struct Content {
    pub locale: String,
    pub bundle: String,
    pub intents: std::collections::BTreeMap<String, Vec<String>>,
    pub negatives: Vec<String>,
}

/// The content of an SSUv1 FlatBuffer, every offset checked.
#[cfg(test)]
pub fn content(data: &[u8]) -> Result<Content, String> {
    let bad = || "invalid shortcut model offset".to_string();
    let u32_at = |at: usize| -> Result<usize, String> {
        let bytes = data.get(at..at + 4).ok_or_else(bad)?;
        Ok(u32::from_le_bytes(bytes.try_into().map_err(|_| bad())?) as usize)
    };
    let u16_at = |at: usize| -> Result<usize, String> {
        let bytes = data.get(at..at + 2).ok_or_else(bad)?;
        Ok(usize::from(u16::from_le_bytes(
            bytes.try_into().map_err(|_| bad())?,
        )))
    };
    // Where field `index` of the table at `at` is, if it is set.
    let field = |at: usize, index: usize| -> Result<Option<usize>, String> {
        let bytes = data.get(at..at + 4).ok_or_else(bad)?;
        let back = i64::from(i32::from_le_bytes(bytes.try_into().map_err(|_| bad())?));
        let at_signed = i64::try_from(at).map_err(|_| bad())?;
        let table = usize::try_from(at_signed - back).map_err(|_| bad())?;
        if 4 + index * 2 >= u16_at(table)? {
            return Ok(None);
        }
        let offset = u16_at(table + 4 + index * 2)?;
        Ok((offset != 0).then_some(at + offset))
    };
    let reference = |at: usize, index: usize| -> Result<usize, String> {
        let p = field(at, index)?.ok_or_else(bad)?;
        Ok(p + u32_at(p)?)
    };
    let vector = |at: usize| -> Result<Vec<usize>, String> {
        let count = u32_at(at)?;
        if at + 4 + 4 * count > data.len() {
            return Err("invalid shortcut model vector".into());
        }
        (0..count)
            .map(|i| {
                let p = at + 4 + 4 * i;
                Ok(p + u32_at(p)?)
            })
            .collect()
    };
    let string = |at: usize| -> Result<String, String> {
        let count = u32_at(at)?;
        let bytes = data
            .get(at + 4..at + 4 + count)
            .ok_or("invalid shortcut model string")?;
        String::from_utf8(bytes.to_vec()).map_err(|_| "invalid shortcut model string".into())
    };
    let phrases = |at: usize| -> Result<Vec<String>, String> {
        let mut phrases = vector(at)?
            .into_iter()
            .map(|t| string(reference(reference(t, 1)?, 0)?))
            .collect::<Result<Vec<_>, _>>()?;
        phrases.sort();
        Ok(phrases)
    };
    let root = u32_at(0)?;
    if u16_at(field(root, 0)?.ok_or_else(bad)?)? != 1 {
        return Err("unsupported shortcut model schema".into());
    }
    let [group] = vector(reference(root, 3)?)?[..] else {
        return Err("a shortcut model must have one group".into());
    };
    let [app] = vector(reference(group, 1)?)?[..] else {
        return Err("a shortcut model must have one app".into());
    };
    let mut intents = std::collections::BTreeMap::new();
    for intent in vector(reference(app, 1)?)? {
        let name = string(reference(intent, 0)?)?;
        if intents
            .insert(name, phrases(reference(intent, 2)?)?)
            .is_some()
        {
            return Err("duplicate shortcut model intent".into());
        }
    }
    Ok(Content {
        locale: string(reference(root, 2)?)?,
        bundle: string(reference(app, 0)?)?,
        intents,
        negatives: phrases(reference(app, 2)?)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/appintents")
            .join(name)
    }

    /// Xcode's model for the fixture app, against ours.
    #[test]
    fn a_shortcut_model_matches_xcodes_phrases_and_negative_examples() {
        let metadata: Value =
            serde_json::from_slice(&std::fs::read(fixture("extract.actionsdata")).unwrap())
                .unwrap();
        let language =
            LanguageModel::new("en", "DataApp", &metadata, &Expansions::english().unwrap())
                .unwrap();
        let (actual, _) = model("dev.sweetpad.DataApp", &language).unwrap();
        let expected = std::fs::read(fixture("DataApp.nlu")).unwrap();
        assert_eq!(content(&actual).unwrap(), content(&expected).unwrap());
    }

    #[test]
    fn a_model_is_stored_as_one_uncompressed_lzfse_block() {
        let dir = tempfile::tempdir().unwrap();
        let metadata: Value =
            serde_json::from_slice(&std::fs::read(fixture("extract.actionsdata")).unwrap())
                .unwrap();
        let language =
            LanguageModel::new("en", "DataApp", &metadata, &Expansions::english().unwrap())
                .unwrap();
        write(dir.path(), "dev.xtool.DataApp", &language).unwrap();
        let frame = std::fs::read(dir.path().join("nlu.lzfse")).unwrap();
        assert!(frame.starts_with(b"bvx-") && frame.ends_with(b"bvx$"));
        let length = u32::from_le_bytes(frame[4..8].try_into().unwrap()) as usize;
        let model = &frame[8..8 + length];
        let decoded = content(model).unwrap();
        assert_eq!(decoded.bundle, "dev.xtool.DataApp");
        assert!(decoded.intents["Greet_0"].contains(&"hey Siri Greet in DataApp".to_owned()));
        // One version marker, named for the model's fingerprint.
        let markers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "version"))
            .collect();
        assert_eq!(markers.len(), 1);
    }
}
