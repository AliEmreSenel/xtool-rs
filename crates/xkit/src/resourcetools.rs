//! The string-catalog compiler SwiftBuild asks for and Linux does not carry.
//!
//! swift-build's SwiftBuild backend compiles a package's string catalogs with
//! `xcstringstool`, a tool of the macOS toolchain, and it looks for a bare
//! tool name in the package root. With nothing there the whole package's
//! build fails, and the app that imports the package loses a module. A
//! string catalog is JSON, and its compile is a transformation the catalog's
//! bytes answer: every key and every localization becomes an entry of the
//! `.strings` file Foundation reads, and a plural key becomes the
//! `.stringsdict` a language's plural rules count with. xtool carries that
//! compiler here, standing as `xcstringstool`.
//!
//! An asset catalog is compiled by `actool`, which stands here as the real
//! tool from the bytes measured in Apple's own catalogs; the compiler lives
//! in [`crate::actool`]. Metal sources are compiled by `metal` and the
//! results linked into a `.metallib` by `metallib`, from the archive layout
//! measured in Apple's own metallibs ([`crate::metal`]). Interface files are
//! compiled by `ibtool`, which stands here as the real compiler, from the
//! NIBArchive container measured in Apple's own compiled interfaces; the
//! compiler lives in [`crate::ibtool`].

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use crate::{Error, Result};

/// The tools SwiftBuild spawns by bare name for a package's resources, and
/// xtool answers at the same name. Every tool the build pipeline runs has a
/// frontend here: a script in the package root execs the build's own program
/// under the tool's name, so any program — SwiftBuild, a shell, a person at
/// a terminal — can run the tool from the command line, and the build has no
/// per-step special handler. Every tool carries a real compiler: the
/// interface tool compiles a storyboard to a `.storyboardc` and a xib to a
/// `.nib`, in the container [`crate::nib`] measures.
pub const TOOLS: [&str; 5] = ["xcstringstool", "actool", "metal", "metallib", "ibtool"];

/// The compiler's own version, as the probe prints it.
const VERSION: &str = "xcstringstool version xtool-1.0\n";

/// The asset compiler's own version.
const ACTOOL_VERSION: &str = "actool version xtool-1.0\n";

/// The version Swift Build's probe reads: the toolchain's own
/// `Contents/version.plist` numbers — `CFBundleVersion` and
/// `CFBundleShortVersionString` of the Xcode a build compiles against.
const SDK_BUNDLE_VERSION: &str = "25183.120.5";
const SDK_SHORT_VERSION: &str = "27.1";

/// Install the compiler in the package root: a script that answers as
/// `program` tells it to, under the tool's own name.
///
/// A tool that is already there is left standing. Writing in place truncates
/// the file first, and the new file carries the default mode until the
/// chmod: a spawn that lands inside that window reports the tool as "not an
/// executable file", which fails the package build of whichever build
/// probes at that moment.
pub fn install(root: &Path, program: &Path) -> Result<()> {
    for tool in TOOLS {
        let file = root.join(tool);
        if file.is_file() {
            continue;
        }
        std::fs::write(
            &file,
            format!("#!/bin/sh\nexec {} {tool} \"$@\"\n", program.display()),
        )?;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

/// Install the compiler in every checkout of a build's SourcePackages. A
/// package's build compiles the targets of the packages it depends on, and
/// SwiftBuild spawns the tool from the root of the dependency being built -
/// not only from the root the build was asked for.
pub fn install_all(checkouts: &Path, program: &Path) -> Result<()> {
    let Ok(entries) = std::fs::read_dir(checkouts) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            install(&path, program)?;
        }
    }
    Ok(())
}

/// The `--version` answer in the format `--output-format` names. Swift
/// Build probes the interface tools with `--version --output-format xml1`
/// and decodes stdout as a plist naming `com.apple.<tool>.version`, whose
/// `bundle-version` and `short-bundle-version` it reads as numbers: a text
/// line is no plist, the decode fails, and the planning that probes the
/// tool dies — measured on the swift-build backend as twelve "Failed to
/// decode version info" errors killing a package's production build. A
/// terminal asks for no format and gets the tool's own line.
pub(crate) fn version_output(tool: &str, args: &[String], text: &str) -> String {
    match value(args, "--output-format") {
        Some("xml1") => format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
             \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
             <plist version=\"1.0\">\n\
             <dict>\n\
             \t<key>com.apple.{tool}.version</key>\n\
             \t<dict>\n\
             \t\t<key>bundle-version</key>\n\
             \t\t<string>{SDK_BUNDLE_VERSION}</string>\n\
             \t\t<key>short-bundle-version</key>\n\
             \t\t<string>{SDK_SHORT_VERSION}</string>\n\
             \t</dict>\n\
             </dict>\n\
             </plist>\n"
        ),
        _ => text.to_owned(),
    }
}

/// Answer one tool's invocation: `xtool <tool> ...`. Every tool has its own
/// frontend; a name that carries no compiler answers that it does not, and
/// the build that needed it fails naming the tool.
pub fn run(tool: &str, args: &[String]) -> Result<()> {
    match tool {
        "actool" => {
            if args.iter().any(|arg| arg == "--version") {
                print!("{}", version_output("actool", args, ACTOOL_VERSION));
                return Ok(());
            }
            return crate::actool::run(args);
        }
        "metal" => {
            if args.iter().any(|arg| arg == "--version") {
                print!("{}", crate::metal::METAL_VERSION);
                return Ok(());
            }
            return crate::metal::run(args);
        }
        "metallib" => {
            if args.iter().any(|arg| arg == "--version") {
                print!("{}", crate::metal::METALLIB_VERSION);
                return Ok(());
            }
            return crate::metal::run_link(args);
        }
        "ibtool" => {
            if args.iter().any(|arg| arg == "--version") {
                print!(
                    "{}",
                    version_output("ibtool", args, crate::ibtool::IBTOOL_VERSION)
                );
                return Ok(());
            }
            return crate::ibtool::run(args);
        }
        "xcstringstool" => {}
        _ => {
            return Err(Error::msg(format!(
                "no tool answers as {tool}: xtool carries a compiler for \
                 every name in TOOLS"
            )));
        }
    }
    if args.iter().any(|arg| arg == "--version") {
        print!("{VERSION}");
        return Ok(());
    }
    // The Info.plist fragment the compile task is told to leave behind, for
    // the bundle's plist assembly to merge. A string catalog adds no
    // bundle keys, so the fragment is an empty dict.
    if let Some(path) = value(args, "--output-partial-info-plist") {
        std::fs::write(path, EMPTY_PLIST)?;
    }
    if args.iter().any(|arg| arg == "generate-symbols") {
        return symbols(args);
    }
    compile(args)
}

/// The argument after `flag`, as the tool was given it.
fn value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.iter()
        .position(|arg| arg == flag)
        .and_then(|index| args.get(index + 1))
        .map(String::as_str)
}

fn read(path: &Path) -> Result<serde_json::Value> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| Error::msg(format!("cannot read {}: {e}", path.display())))?;
    serde_json::from_str(&text).map_err(|e| Error::msg(format!("{path:?} is not JSON: {e}")))
}

fn stem(path: &Path) -> String {
    path.file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

/// The keys a catalog carries, in the sorted order serde_json's map gives.
fn entries(catalog: &serde_json::Value) -> Vec<(String, serde_json::Value)> {
    catalog
        .get("strings")
        .and_then(|v| v.as_object())
        .map(|map| map.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default()
}

/// A catalog's compile, `xcstringstool compile`: one `.strings` per language,
/// in the layouts Xcode's naming has for them, and one `.stringsdict` per
/// language a plural key counts with. The dry run is a probe: it reads the
/// catalog and writes nothing.
fn compile(args: &[String]) -> Result<()> {
    let Some(dir) = value(args, "--output-directory") else {
        return Ok(());
    };
    let dry_run = args.iter().any(|arg| arg == "--dry-run");
    for input in args.iter().filter(|arg| arg.ends_with(".xcstrings")) {
        let catalog = read(Path::new(input.as_str()))?;
        let base = stem(Path::new(input.as_str()));
        let source = catalog
            .get("sourceLanguage")
            .and_then(|value| value.as_str())
            .unwrap_or("en");
        for language in languages(&catalog) {
            let mut plain: Vec<(String, String, Option<String>)> = Vec::new();
            let mut plurals: Vec<(String, BTreeMap<String, String>)> = Vec::new();
            for (key, entry) in entries(&catalog) {
                // A key the catalog marks stale is not compiled: the
                // source no longer calls it.
                if entry.get("extractionState").and_then(|v| v.as_str()) == Some("stale") {
                    continue;
                }
                let loc = entry
                    .get("localizations")
                    .and_then(|v| v.get(language.as_str()));
                let variants = loc
                    .and_then(|v| v.get("variants"))
                    .and_then(|v| v.as_object())
                    .map(|map| {
                        map.iter()
                            .filter_map(|(category, variant)| {
                                variant
                                    .get("stringUnit")?
                                    .get("value")?
                                    .as_str()
                                    .map(|value| (category.clone(), value.to_owned()))
                            })
                            .collect::<BTreeMap<_, _>>()
                    })
                    .filter(|map: &BTreeMap<String, String>| !map.is_empty());
                if let Some(map) = variants {
                    plurals.push((key, map));
                    continue;
                }
                let value = loc
                    .and_then(|v| v.get("stringUnit"))
                    .and_then(|v| v.get("value"))
                    .and_then(|v| v.as_str())
                    .map(str::to_owned)
                    // The source language keeps the key as its value when
                    // the catalog carries none.
                    .or_else(|| (language == source).then(|| key.clone()));
                let Some(value) = value else { continue };
                let comment = entry
                    .get("comments")
                    .and_then(|v| v.as_array())
                    .and_then(|list| list.first())
                    .and_then(|c| c.get("value"))
                    .and_then(|v| v.as_str())
                    .map(str::to_owned);
                plain.push((key, value, comment));
            }
            if plain.is_empty() && plurals.is_empty() {
                continue;
            }
            if dry_run {
                continue;
            }
            let lproj = Path::new(dir).join(format!("{language}.lproj"));
            std::fs::create_dir_all(&lproj)?;
            if !plain.is_empty() {
                let text = strings_text(&plain);
                // The layout a bundle's copy reads, and the flat layout
                // the build's own naming has for the same file.
                std::fs::write(lproj.join(format!("{base}.strings")), &text)?;
                std::fs::write(
                    Path::new(dir).join(format!("{base}.{language}.strings")),
                    &text,
                )?;
            }
            if !plurals.is_empty() {
                let text = stringsdict_text(&plurals, &language)?;
                std::fs::write(lproj.join(format!("{base}.stringsdict")), &text)?;
                std::fs::write(
                    Path::new(dir).join(format!("{base}.{language}.stringsdict")),
                    &text,
                )?;
            }
        }
    }
    Ok(())
}

/// The languages one string catalog declares: its source language, and every
/// localization of every entry.
fn languages(catalog: &serde_json::Value) -> Vec<String> {
    let mut list: Vec<String> = Vec::new();
    if let Some(source) = catalog
        .get("sourceLanguage")
        .and_then(|value| value.as_str())
    {
        list.push(source.to_owned());
    }
    let Some(strings) = catalog.get("strings").and_then(|v| v.as_object()) else {
        return list;
    };
    for entry in strings.values().filter_map(|v| v.as_object()) {
        let Some(localizations) = entry.get("localizations").and_then(|v| v.as_object()) else {
            continue;
        };
        for language in localizations.keys() {
            if !list.iter().any(|have| have == language) {
                list.push(language.clone());
            }
        }
    }
    list
}

/// One language's `.strings`: the OpenStep text Foundation reads, every
/// entry under the comment the catalog carries.
fn strings_text(entries: &[(String, String, Option<String>)]) -> String {
    let mut text = String::new();
    for (key, value, comment) in entries {
        if let Some(comment) = comment {
            text.push_str(&format!("/* {} */\n", comment.replace("*/", "* /")));
        }
        text.push_str(&format!("\"{}\" = \"{}\";\n", escape(key), escape(value)));
    }
    text
}

fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ => out.push(ch),
        }
    }
    out
}

/// One language's `.stringsdict`: the YAML plist a plural count reads, each
/// key under the variants its language's plural rules count with.
fn stringsdict_text(
    plurals: &[(String, BTreeMap<String, String>)],
    language: &str,
) -> Result<String> {
    let keep = categories(language);
    let mut file = serde_json::Map::new();
    for (key, variants) in plurals {
        let mut strings = serde_json::Map::new();
        for (category, value) in variants {
            if keep.is_empty() || keep.iter().any(|c| c == category) {
                strings.insert(category.clone(), serde_json::Value::String(value.clone()));
            }
        }
        if strings.is_empty() {
            continue;
        }
        let mut entry = serde_json::Map::new();
        entry.insert("strings".to_owned(), serde_json::Value::Object(strings));
        // The token the count is read as: the argument's own value.
        entry.insert(
            "singular".to_owned(),
            serde_json::Value::String("%@".to_owned()),
        );
        file.insert(key.clone(), serde_json::Value::Object(entry));
    }
    let body = serde_yaml::to_string(&serde_json::Value::Object(file))
        .map_err(|e| Error::msg(format!("stringsdict is not writable: {e}")))?;
    Ok(format!("%YAML 1.2\n---\n{body}"))
}

/// The CLDR cardinal categories one language counts with. A language the
/// table does not carry keeps the variants its catalog spells.
fn categories(language: &str) -> &'static [&'static str] {
    match language.split(['-', '_']).next().unwrap_or(language) {
        "az" | "bm" | "bo" | "dz" | "ia" | "id" | "ig" | "jbo" | "ja" | "km" | "ko" | "ln"
        | "lo" | "mg" | "mi" | "ms" | "my" | "su" | "th" | "tn" | "vi" | "wo" | "zh" => &["other"],
        "af" | "bg" | "bn" | "da" | "de" | "el" | "en" | "es" | "et" | "eu" | "fa" | "fi"
        | "gl" | "gu" | "ha" | "hu" | "is" | "it" | "ka" | "kk" | "kn" | "ku" | "ml" | "mn"
        | "nb" | "nl" | "nn" | "no" | "om" | "or" | "pa" | "pt" | "so" | "sq" | "sv" | "sw"
        | "ta" | "te" | "tk" | "tr" | "ur" | "uz" | "yo" | "zu" => &["one", "other"],
        "ar" => &["zero", "one", "two", "few", "many", "other"],
        "bs" | "cs" | "hr" | "pl" | "ru" | "sh" | "sk" | "sr" | "uk" => {
            &["one", "few", "many", "other"]
        }
        "fr" => &["one", "many", "other"],
        "he" => &["one", "two", "many", "other"],
        "lt" | "ro" => &["one", "few", "other"],
        "mt" => &["one", "few", "many", "other"],
        "ga" => &["one", "two", "few", "many", "other"],
        _ => &[],
    }
}

/// The symbols generation, `xcstringstool generate-symbols`: one Swift
/// source, one declaration per key, as the module's compile lists it.
fn symbols(args: &[String]) -> Result<()> {
    let Some(dir) = value(args, "--output-directory") else {
        return Ok(());
    };
    std::fs::create_dir_all(dir)?;
    for input in args.iter().filter(|arg| arg.ends_with(".xcstrings")) {
        let catalog = read(Path::new(input.as_str()))?;
        let base = stem(Path::new(input.as_str()));
        let mut out = String::from(
            "// Generated by xtool's xcstringstool. Do not edit.\n\
             \nimport Foundation\n\ninternal enum ",
        );
        out.push_str(&enum_name(&base));
        out.push_str(" {\n");
        let mut names: Vec<String> = Vec::new();
        for (key, entry) in entries(&catalog) {
            if entry.get("extractionState").and_then(|v| v.as_str()) == Some("stale") {
                continue;
            }
            if let Some(comment) = entry
                .get("comments")
                .and_then(|v| v.as_array())
                .and_then(|list| list.first())
                .and_then(|c| c.get("value"))
                .and_then(|v| v.as_str())
            {
                out.push_str("    /// ");
                out.push_str(&comment.replace('\n', "\n    /// "));
                out.push('\n');
            }
            let mut name = identifier(&key);
            if names.contains(&name) {
                let mut index = 1;
                while names.contains(&format!("{name}_{index}")) {
                    index += 1;
                }
                name = format!("{name}_{index}");
            }
            names.push(name.clone());
            out.push_str(&format!(
                "    internal static let {name}: LocalizedStringResource = \"{}\";\n",
                escape(&key)
            ));
        }
        out.push_str("}\n");
        std::fs::write(
            Path::new(dir).join(format!("GeneratedStringSymbols_{base}.swift")),
            out,
        )?;
    }
    Ok(())
}

/// A key as a Swift identifier: the non-words split, the words joined in
/// camel case, a leading digit's word named, a reserved word marked.
fn identifier(key: &str) -> String {
    let words: Vec<&str> = key
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    let mut name = String::new();
    for (at, word) in words.iter().enumerate() {
        if at == 0 {
            name.push_str(&word.to_lowercase());
        } else {
            let mut letters = word.chars();
            if let Some(first) = letters.next() {
                name.extend(first.to_uppercase());
                name.push_str(letters.as_str());
            }
        }
    }
    if name.is_empty() {
        return "key".to_owned();
    }
    if name.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        name = format!("key_{name}");
    }
    if KEYWORDS.contains(&name.as_str()) {
        name.push('_');
    }
    name
}

fn enum_name(base: &str) -> String {
    let name = identifier(base);
    let mut letters = name.chars();
    match letters.next() {
        Some(first) => first.to_uppercase().collect::<String>() + letters.as_str(),
        None => "Catalog".to_owned(),
    }
}

const KEYWORDS: [&str; 16] = [
    "as",
    "break",
    "case",
    "catch",
    "class",
    "default",
    "else",
    "enum",
    "extension",
    "false",
    "for",
    "func",
    "if",
    "in",
    "return",
    "true",
];

/// The partial Info.plist a compile leaves for the bundle's plist. A string
/// catalog adds no bundle keys, so the dict is empty.
const EMPTY_PLIST: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
</dict>
</plist>
"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("xtool-res-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp");
        dir
    }

    const CATALOG: &str = r#"{
        "sourceLanguage": "en",
        "strings": {
            "hello": {
                "localizations": {
                    "en": { "stringUnit": { "state": "translated", "value": "Hello" } },
                    "de": { "stringUnit": { "state": "translated", "value": "Hallo" } }
                },
                "comments": [{ "value": "A greeting" }]
            },
            "cats": {
                "localizations": {
                    "en": { "variants": {
                        "one": { "stringUnit": { "value": "%d cat" } },
                        "other": { "stringUnit": { "value": "%d cats" } }
                    } },
                    "ja": { "variants": {
                        "one": { "stringUnit": { "value": "%d 匹" } },
                        "other": { "stringUnit": { "value": "%d 匹" } }
                    } }
                }
            },
            "gone": {
                "extractionState": "stale",
                "localizations": { "en": { "stringUnit": { "value": "Old" } } }
            }
        },
        "version": "1.0"
    }"#;

    fn catalog(dir: &Path) -> std::path::PathBuf {
        let file = dir.join("Localizable.xcstrings");
        std::fs::write(&file, CATALOG).expect("write");
        file
    }

    #[test]
    fn the_compiler_installs_under_its_own_name_alone() {
        let root = temp("install");
        install(&root, Path::new("/bin/xtool")).expect("installs");
        let file = root.join("xcstringstool");
        assert!(file.is_file());
        let mode = std::fs::metadata(&file).expect("meta").permissions().mode();
        assert_eq!(mode & 0o111, 0o111, "executable");
        // The asset compiler, the Metal tools and the interface compiler
        // stand beside the string compiler: every carried tool stands.
        assert!(root.join("actool").is_file());
        assert!(root.join("metal").is_file());
        assert!(root.join("metallib").is_file());
        assert!(root.join("ibtool").is_file());
    }

    #[test]
    fn every_carried_tool_answers_its_version() {
        for tool in TOOLS {
            run(tool, &["--version".to_owned()]).expect("the tool answers");
        }
    }

    #[test]
    fn an_interface_compiles_under_the_tools_own_name() {
        // The tool the build spawns compiles for real: a xib's archive is
        // the container, read back by the reader that measures it.
        let dir = temp("ibtool");
        let input = dir.join("Cell.xib");
        std::fs::write(
            &input,
            r#"<?xml version="1.0" encoding="UTF-8"?>
<document type="com.apple.InterfaceBuilder3.CocoaTouch.XIB" version="3.0">
    <objects>
        <tableViewCell id="KGk-i7-Jjw"><subviews>
            <label id="Kf8-0T-3Hb"><string key="text">Hello</string></label>
        </subviews></tableViewCell>
    </objects>
</document>"#,
        )
        .expect("write");
        let out = dir.join("Cell.nib");
        run(
            "ibtool",
            &[
                "--compile".to_owned(),
                out.display().to_string(),
                input.display().to_string(),
            ],
        )
        .expect("compiles");
        let archive = crate::nib::Archive::read(&std::fs::read(&out).expect("nib")).expect("reads");
        assert!(archive.objects >= 2, "objects: {}", archive.objects);
    }

    #[test]
    fn an_installed_tool_stands_through_the_next_install() {
        let root = temp("keep");
        install(&root, Path::new("/bin/xtool")).expect("installs");
        let file = root.join("xcstringstool");
        std::fs::write(&file, "kept").expect("replaced");
        install(&root, Path::new("/bin/other")).expect("installs again");
        // A rewrite truncates the file first: a build's tool probe that
        // lands in that window fails the spawn. The file is left standing.
        assert_eq!(std::fs::read_to_string(&file).expect("text"), "kept");
    }

    #[test]
    fn a_catalog_compiles_to_real_localized_values() {
        let dir = temp("compile");
        catalog(&dir);
        let out = dir.join("out");
        run(
            "xcstringstool",
            &[
                "compile".to_owned(),
                "--output-directory".to_owned(),
                out.display().to_string(),
                dir.join("Localizable.xcstrings").display().to_string(),
            ],
        )
        .expect("compiles");
        let english =
            std::fs::read_to_string(out.join("en.lproj").join("Localizable.strings")).expect("en");
        assert!(english.contains("\"hello\" = \"Hello\";"), "{english}");
        assert!(english.contains("/* A greeting */"), "{english}");
        let german =
            std::fs::read_to_string(out.join("de.lproj").join("Localizable.strings")).expect("de");
        assert!(german.contains("\"hello\" = \"Hallo\";"), "{german}");
        // A stale key is not compiled.
        assert!(!english.contains("gone"), "{english}");
        // A plural key leaves the .strings: it lives in the stringsdict.
        assert!(!english.contains("cats"), "{english}");
        // The flat layout the build's naming has, as well.
        assert!(out.join("Localizable.en.strings").is_file());
    }

    #[test]
    fn a_plural_key_compiles_to_a_stringsdict_of_the_languages_rules() {
        let dir = temp("plurals");
        catalog(&dir);
        let out = dir.join("out");
        run(
            "xcstringstool",
            &[
                "compile".to_owned(),
                "--output-directory".to_owned(),
                out.display().to_string(),
                dir.join("Localizable.xcstrings").display().to_string(),
            ],
        )
        .expect("compiles");
        // The file is a YAML 1.2 document: the header line, then one key
        // per plural rule, whose `strings` map carries the language's own
        // CLDR categories and whose `singular` names the count's format.
        // The quoting style is the serializer's business, so the rules are
        // read back as YAML, not matched as text.
        let english = std::fs::read_to_string(out.join("en.lproj").join("Localizable.stringsdict"))
            .expect("en");
        assert!(english.starts_with("%YAML 1.2\n---\n"), "{english}");
        let body = english.trim_start_matches("%YAML 1.2\n---\n");
        let tree: serde_json::Value =
            serde_yaml::from_str(body).expect("the stringsdict is valid YAML");
        let cats = &tree["cats"];
        assert_eq!(cats["strings"]["one"], "%d cat", "{english}");
        assert_eq!(cats["strings"]["other"], "%d cats", "{english}");
        assert_eq!(cats["singular"], "%@", "{english}");
        // A language with one plural form keeps only the `other` variant.
        let japanese =
            std::fs::read_to_string(out.join("ja.lproj").join("Localizable.stringsdict"))
                .expect("ja");
        let tree: serde_json::Value =
            serde_yaml::from_str(japanese.trim_start_matches("%YAML 1.2\n---\n"))
                .expect("the Japanese stringsdict is valid YAML");
        assert_eq!(tree["cats"]["strings"]["other"], "%d 匹", "{japanese}");
        assert!(tree["cats"]["strings"].get("one").is_none(), "{japanese}");
    }

    #[test]
    fn the_dry_run_is_a_probe_writing_nothing() {
        let dir = temp("dry");
        catalog(&dir);
        let out = dir.join("out");
        run(
            "xcstringstool",
            &[
                "compile".to_owned(),
                "--dry-run".to_owned(),
                "--output-directory".to_owned(),
                out.display().to_string(),
                dir.join("Localizable.xcstrings").display().to_string(),
            ],
        )
        .expect("probes");
        assert!(!out.exists());
    }

    #[test]
    fn symbols_are_generated_from_the_catalogs_keys() {
        let dir = temp("symbols");
        catalog(&dir);
        let out = dir.join("DerivedSources");
        run(
            "xcstringstool",
            &[
                "generate-symbols".to_owned(),
                "--language".to_owned(),
                "swift".to_owned(),
                "--output-directory".to_owned(),
                out.display().to_string(),
                dir.join("Localizable.xcstrings").display().to_string(),
            ],
        )
        .expect("generates");
        let source = std::fs::read_to_string(out.join("GeneratedStringSymbols_Localizable.swift"))
            .expect("swift");
        assert!(source.contains("internal enum Localizable"), "{source}");
        assert!(
            source.contains("internal static let hello: LocalizedStringResource = \"hello\";"),
            "{source}"
        );
        // A stale key names no symbol.
        assert!(!source.contains("gone"), "{source}");
    }

    #[test]
    fn an_interface_tool_names_the_interface_it_needs() {
        // The compiler is carried; with no document to compile it names
        // what it needs.
        let error = run("ibtool", &[]).unwrap_err().to_string();
        assert!(error.contains("ibtool"), "{error}");
        assert!(error.contains("interface"), "{error}");
    }

    #[test]
    fn the_version_probe_names_the_compiler_itself() {
        assert!(
            VERSION.starts_with("xcstringstool version xtool-"),
            "{VERSION}"
        );
    }

    #[test]
    fn a_version_probe_with_a_format_answers_the_plist_swift_build_decodes() {
        // Swift Build runs `--version --output-format xml1` and decodes
        // stdout as a plist naming com.apple.<tool>.version, reading both
        // versions as numbers.
        let args: Vec<String> = ["--version", "--output-format", "xml1"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        for tool in ["actool", "ibtool"] {
            let answer = version_output(tool, &args, "text");
            let value = plist::from_bytes::<plist::Value>(answer.as_bytes())
                .expect("the answer is a plist");
            let key = format!("com.apple.{tool}.version");
            let dict = value
                .as_dictionary()
                .and_then(|d| d.get(&key))
                .and_then(|d| d.as_dictionary())
                .unwrap_or_else(|| panic!("{key}: {answer}"));
            for field in ["bundle-version", "short-bundle-version"] {
                let s = dict
                    .get(field)
                    .and_then(|v| v.as_string())
                    .unwrap_or_else(|| panic!("{tool}: {field}"));
                assert!(
                    s.split('.')
                        .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit())),
                    "{tool}: {field} is no numeric version: {s}"
                );
            }
        }
    }

    #[test]
    fn a_version_probe_without_a_format_answers_the_tools_own_line() {
        let args: Vec<String> = ["--version"].iter().map(|s| s.to_string()).collect();
        assert_eq!(
            version_output("actool", &args, ACTOOL_VERSION),
            ACTOOL_VERSION
        );
    }
}
