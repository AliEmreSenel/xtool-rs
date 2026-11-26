//! App Intents metadata: what Xcode's "Extract App Intents Metadata" build
//! step writes into a bundle, `Metadata.appintents`, so the system learns
//! of an app's intents, entities, queries, enums and App Shortcuts without
//! running it. Shortcuts, Siri and Spotlight read it at install.
//!
//! Xcode's step reads the constant values the Swift compiler records for
//! the types that conform to the protocols in [`PROTOCOLS`]: a
//! `.swiftconstvalues` file a compile writes beside its object when asked
//! with `-emit-const-values-path` and `-const-gather-protocols-list`.

mod metadata;
mod nlu;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

/// The protocols whose conformances the compiler records constant values
/// for: Xcode 27's `SWIFT_EMIT_CONST_VALUE_PROTOCOLS`.
pub const PROTOCOLS: [&str; 19] = [
    "AnyResolverProviding",
    "AppEntity",
    "AppEnum",
    "AppExtension",
    "AppIntent",
    "AppIntentsPackage",
    "AppShortcutProviding",
    "AppShortcutsProvider",
    "AppUnionValue",
    "AppUnionValueCasesProviding",
    "DynamicOptionsProvider",
    "EntityQuery",
    "ExtensionPointDefining",
    "IntentValueQuery",
    "Resolver",
    "TransientEntity",
    "_AssistantIntentsProvider",
    "_GenerativeFunctionExtractable",
    "_IntentValueRepresentable",
];

/// The file `-const-gather-protocols-list` reads: the protocol names as a
/// JSON array.
pub fn protocols_list() -> String {
    serde_json::to_string(&PROTOCOLS).unwrap_or_default()
}

/// What a bundle's metadata came to.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// `Metadata.appintents` was written.
    Written,
    /// The sources declare nothing the system registers: no metadata, and
    /// any a previous build left is gone.
    Nothing,
}

/// The types the compiles recorded, merged by name: a type a module's
/// compile records twice is the same type.
fn read_types(const_values: &[PathBuf]) -> Result<Vec<Value>, String> {
    let mut types = BTreeMap::new();
    for path in const_values {
        let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let values: Vec<Value> =
            serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))?;
        for value in values {
            if let Some(name) = value["typeName"].as_str() {
                types.entry(name.to_owned()).or_insert(value);
            }
        }
    }
    Ok(types.into_values().collect())
}

/// Write `bundle`'s `Metadata.appintents` from the constant values the
/// compiles of its sources recorded. `tools_version` is the Xcode build the
/// bundle is built as, which `version.json` names. An error names what the
/// metadata cannot describe yet; the bundle is then left without any.
pub fn write_metadata(
    const_values: &[PathBuf],
    bundle: &Path,
    tools_version: &str,
) -> Result<Outcome, String> {
    let output = bundle.join("Metadata.appintents");
    if output.exists() {
        std::fs::remove_dir_all(&output).map_err(|e| format!("{}: {e}", output.display()))?;
    }
    let types = read_types(const_values)?;
    let metadata = metadata::extract(&types)?;
    let empty = |key: &str| match &metadata[key] {
        Value::Object(map) => map.is_empty(),
        Value::Array(items) => items.is_empty(),
        _ => true,
    };
    if ["actions", "entities", "enums", "queries"]
        .into_iter()
        .all(empty)
    {
        return Ok(Outcome::Nothing);
    }
    write_json(&output.join("extract.actionsdata"), &metadata)?;
    write_json(
        &output.join("version.json"),
        &json!({"toolsVersion": tools_version, "version": "3.0"}),
    )?;
    Ok(Outcome::Written)
}

/// Write the App Shortcuts phrase models of `bundle`, from the shortcuts
/// its `Metadata.appintents` lists, as Xcode's training step does after
/// the extraction: one model in `Metadata.appintents/nlu` for a bundle
/// with no localizations, one in each `<locale>.lproj/nlu.appintents` for
/// a localized one, its phrases translated by the locale's
/// `AppShortcuts.strings`. Phrases are expanded the way English says them;
/// a locale in another language is left without a model, and the warnings
/// returned name each. A bundle without shortcuts keeps no model.
pub fn write_shortcut_models(bundle: &Path) -> Result<Vec<String>, String> {
    let output = bundle.join("Metadata.appintents");
    let registration = output.join("extract.actionsdata");
    let metadata: Value = match std::fs::read(&registration) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|e| format!("{}: {e}", registration.display()))?,
        Err(_) => Value::Null,
    };
    let info = strings(&bundle.join("Info.plist"))?;
    let mut locales = Vec::new();
    for entry in std::fs::read_dir(bundle).map_err(|e| format!("{}: {e}", bundle.display()))? {
        let path = entry.map_err(|e| e.to_string())?.path();
        if path.is_dir() && path.extension().is_some_and(|e| e == "lproj") {
            if let Some(name) = path.file_stem().and_then(|n| n.to_str()) {
                if name != "Base" {
                    locales.push(name.to_owned());
                }
            }
        }
    }
    locales.sort();
    let localized = !locales.is_empty();
    if !localized {
        locales.push("en".to_owned());
    }
    let mut warnings = Vec::new();
    let mut languages = Vec::new();
    let has_shortcuts = metadata["autoShortcuts"]
        .as_array()
        .is_some_and(|s| !s.is_empty());
    if has_shortcuts {
        let bundle_id = info
            .get("CFBundleIdentifier")
            .ok_or("App Shortcuts need a CFBundleIdentifier in Info.plist")?;
        let app = info
            .get("CFBundleDisplayName")
            .or_else(|| info.get("CFBundleName"))
            .ok_or("App Shortcuts need a CFBundleDisplayName or CFBundleName in Info.plist")?;
        for locale in &locales {
            let english = locale == "en" || locale.starts_with("en-") || locale.starts_with("en_");
            if !english {
                warnings.push(format!(
                    "the {locale} localization has no App Shortcuts phrase model: xtool expands phrases the way English says them"
                ));
                continue;
            }
            let folder = bundle.join(format!("{locale}.lproj"));
            let names = strings(&folder.join("InfoPlist.strings"))?;
            let app = names
                .get("CFBundleDisplayName")
                .or_else(|| names.get("CFBundleName"))
                .unwrap_or(app);
            let mut translated = metadata.clone();
            localize(
                &mut translated,
                &strings(&folder.join("AppShortcuts.strings"))?,
            )?;
            languages.push((
                nlu::LanguageModel::new(locale, app, &translated, &nlu::Expansions::english()?)?,
                bundle_id.clone(),
            ));
        }
    }
    // The models of a previous build that this one does not write.
    for entry in std::fs::read_dir(bundle).map_err(|e| e.to_string())? {
        let path = entry.map_err(|e| e.to_string())?.path();
        let model = path.join("nlu.appintents");
        if path.extension().is_some_and(|e| e == "lproj")
            && model.is_dir()
            && !languages
                .iter()
                .any(|(l, _)| path.file_stem().is_some_and(|s| s == l.locale.as_str()))
        {
            std::fs::remove_dir_all(&model).map_err(|e| format!("{}: {e}", model.display()))?;
        }
    }
    let module = output.join("nlu");
    if module.is_dir() && (localized || languages.is_empty()) {
        std::fs::remove_dir_all(&module).map_err(|e| format!("{}: {e}", module.display()))?;
    }
    for (language, bundle_id) in &languages {
        let directory = if localized {
            bundle.join(format!("{}.lproj/nlu.appintents", language.locale))
        } else {
            module.clone()
        };
        nlu::write(&directory, bundle_id, language)?;
    }
    Ok(warnings)
}

/// `value` with each localized string's `key` replaced by its translation.
fn localize(value: &mut Value, strings: &BTreeMap<String, String>) -> Result<(), String> {
    match value {
        Value::Object(map) => {
            if let Some(Value::String(key)) = map.get_mut("key") {
                if let Some(translation) = strings.get(key.as_str()) {
                    if key.contains("${applicationName}")
                        && !translation.contains("${applicationName}")
                    {
                        return Err(format!(
                            "the shortcut phrase '{key}' loses ${{applicationName}} in its translation"
                        ));
                    }
                    key.clone_from(translation);
                }
            }
            for member in map.values_mut() {
                localize(member, strings)?;
            }
        }
        Value::Array(items) => {
            for member in items {
                localize(member, strings)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// A strings table, or a property list's string values: an absent file is
/// an empty table. A `.strings` file is OpenStep text, UTF-8 or UTF-16, or
/// a property list once compiled.
fn strings(path: &Path) -> Result<BTreeMap<String, String>, String> {
    let Ok(data) = std::fs::read(path) else {
        return Ok(BTreeMap::new());
    };
    let value = if data.starts_with(b"bplist00") || data.starts_with(b"<?xml") {
        plist::Value::from_reader(std::io::Cursor::new(&data))
            .map_err(|e| format!("{}: {e}", path.display()))?
    } else {
        let text = if data.starts_with(&[0xff, 0xfe]) || data.starts_with(&[0xfe, 0xff]) {
            let little = data[0] == 0xff;
            let units: Vec<u16> = data[2..]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&b| {
                    if little {
                        u16::from_le_bytes(b)
                    } else {
                        u16::from_be_bytes(b)
                    }
                })
                .collect();
            String::from_utf16(&units).map_err(|e| format!("{}: {e}", path.display()))?
        } else {
            String::from_utf8(data).map_err(|e| format!("{}: {e}", path.display()))?
        };
        let text = text.trim_start_matches('\u{feff}');
        crate::openstep::parse(&format!("{{{text}}}"))
            .map_err(|e| format!("{}: {e}", path.display()))?
    };
    Ok(value
        .as_dictionary()
        .map(|dict| {
            dict.iter()
                .filter_map(|(k, v)| v.as_string().map(|v| (k.clone(), v.to_owned())))
                .collect()
        })
        .unwrap_or_default())
}

fn write_json(path: &Path, value: &Value) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let bytes = serde_json::to_vec_pretty(value).map_err(|e| e.to_string())?;
    std::fs::write(path, bytes).map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixtures() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/appintents")
    }

    /// The fields the comparison leaves out: which tool wrote the file, and
    /// the order of a parameter's resolvers, which Xcode does not keep.
    fn normalize(value: &mut Value) {
        match value {
            Value::Object(object) => {
                for (key, v) in object {
                    if key == "generator" {
                        *v = json!({"name": "normalized"});
                    } else if key == "resolvableInputTypes" {
                        if let Some(items) = v.as_array_mut() {
                            items.sort_by_key(Value::to_string);
                        }
                    } else {
                        normalize(v);
                    }
                }
            }
            Value::Array(values) => values.iter_mut().for_each(normalize),
            _ => {}
        }
    }

    /// Xcode 27.2's own extraction of the fixtures' sources, against ours.
    #[test]
    fn intents_entities_queries_enums_and_shortcuts_match_xcode() {
        for (input, expected) in [
            ("DataApp.swiftconstvalues", "extract.actionsdata"),
            ("Types.swiftconstvalues", "Types.actionsdata"),
            ("Files.swiftconstvalues", "Files.actionsdata"),
        ] {
            let types = read_types(&[fixtures().join(input)]).unwrap();
            let mut actual = metadata::extract(&types).unwrap();
            let mut expected: Value =
                serde_json::from_slice(&std::fs::read(fixtures().join(expected)).unwrap()).unwrap();
            normalize(&mut actual);
            normalize(&mut expected);
            assert_eq!(actual, expected, "{input}");
        }
    }

    #[test]
    fn a_bundle_takes_its_metadata_and_drops_it_with_its_last_intent() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = dir.path().join("DataApp.app");
        let values = dir.path().join("DataApp.swiftconstvalues");
        std::fs::copy(fixtures().join("DataApp.swiftconstvalues"), &values).unwrap();
        assert_eq!(
            write_metadata(std::slice::from_ref(&values), &bundle, "27B52"),
            Ok(Outcome::Written)
        );
        let written: Value = serde_json::from_slice(
            &std::fs::read(bundle.join("Metadata.appintents/extract.actionsdata")).unwrap(),
        )
        .unwrap();
        assert_eq!(written["generator"]["name"], "xtool");
        assert!(written["actions"]["Greet"].is_object());
        let version: Value = serde_json::from_slice(
            &std::fs::read(bundle.join("Metadata.appintents/version.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(version, json!({"toolsVersion": "27B52", "version": "3.0"}));
        std::fs::write(&values, "[]").unwrap();
        assert_eq!(
            write_metadata(&[values], &bundle, "27B52"),
            Ok(Outcome::Nothing)
        );
        assert!(!bundle.join("Metadata.appintents").exists());
    }

    fn plist(path: &Path, entries: &[(&str, &str)]) {
        let mut dict = plist::Dictionary::new();
        for (k, v) in entries {
            dict.insert((*k).to_owned(), plist::Value::from(*v));
        }
        plist::Value::Dictionary(dict).to_file_xml(path).unwrap();
    }

    #[test]
    fn a_bundles_shortcuts_take_a_phrase_model_in_each_english_localization() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = dir.path().join("DataApp.app");
        let values = dir.path().join("DataApp.swiftconstvalues");
        std::fs::copy(fixtures().join("DataApp.swiftconstvalues"), &values).unwrap();
        write_metadata(std::slice::from_ref(&values), &bundle, "27.1").unwrap();
        plist(
            &bundle.join("Info.plist"),
            &[
                ("CFBundleIdentifier", "dev.xtool.DataApp"),
                ("CFBundleName", "DataApp"),
            ],
        );
        // No localizations: one model beside the metadata.
        assert!(write_shortcut_models(&bundle).unwrap().is_empty());
        assert!(bundle.join("Metadata.appintents/nlu/nlu.lzfse").is_file());
        // Localized: a model in each English localization, its phrases
        // translated, and a warning for the rest.
        std::fs::create_dir_all(bundle.join("en-GB.lproj")).unwrap();
        std::fs::write(
            bundle.join("en-GB.lproj/AppShortcuts.strings"),
            "\"Greet in ${applicationName}\" = \"Greet me in ${applicationName}\";",
        )
        .unwrap();
        std::fs::create_dir_all(bundle.join("fr.lproj")).unwrap();
        let warnings = write_shortcut_models(&bundle).unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("fr"));
        assert!(!bundle.join("Metadata.appintents/nlu").exists());
        let frame = std::fs::read(bundle.join("en-GB.lproj/nlu.appintents/nlu.lzfse")).unwrap();
        let length = u32::from_le_bytes(frame[4..8].try_into().unwrap()) as usize;
        let content = nlu::content(&frame[8..8 + length]).unwrap();
        assert!(content.intents["Greet_0"].contains(&"Greet me in DataApp".to_owned()));
        assert!(!bundle.join("fr.lproj/nlu.appintents").exists());
    }

    #[test]
    fn a_translation_that_loses_the_app_name_is_refused() {
        let mut metadata = json!({"phraseTemplates": [{"key": "Greet in ${applicationName}"}]});
        let translations = BTreeMap::from([(
            "Greet in ${applicationName}".to_owned(),
            "Saluer".to_owned(),
        )]);
        assert!(localize(&mut metadata, &translations)
            .unwrap_err()
            .contains("${applicationName}"));
    }

    #[test]
    fn a_utf16_strings_table_reads() {
        let dir = tempfile::tempdir().unwrap();
        let table = dir.path().join("AppShortcuts.strings");
        let text = "\"Greet in ${applicationName}\" = \"Saluer dans ${applicationName}\";";
        let mut data = vec![0xff, 0xfe];
        for unit in text.encode_utf16() {
            data.extend(unit.to_le_bytes());
        }
        std::fs::write(&table, data).unwrap();
        assert_eq!(
            strings(&table).unwrap()["Greet in ${applicationName}"],
            "Saluer dans ${applicationName}"
        );
    }

    #[test]
    fn the_protocols_list_is_a_json_array() {
        let list: Vec<String> = serde_json::from_str(&protocols_list()).unwrap();
        assert!(list.iter().any(|p| p == "AppIntent"));
        assert_eq!(list.len(), PROTOCOLS.len());
    }
}
