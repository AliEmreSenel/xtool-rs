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

    #[test]
    fn the_protocols_list_is_a_json_array() {
        let list: Vec<String> = serde_json::from_str(&protocols_list()).unwrap();
        assert!(list.iter().any(|p| p == "AppIntent"));
        assert_eq!(list.len(), PROTOCOLS.len());
    }
}
