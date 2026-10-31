//! The resource tools SwiftBuild asks for and Linux does not carry.
//!
//! swift-build's SwiftBuild backend compiles a package's assets, interfaces
//! and string catalogs with `actool`, `ibtool` and `xcstringstool` - tools of
//! the macOS toolchain - and it looks for a bare tool name in the package
//! root. With nothing there the whole package's build fails, and the app that
//! imports the package loses a module: a wall no source of the app can move.
//! A package's code builds without compiled resources, so xtool leaves a
//! stub in the checkout: it answers the tool's version probe as the real tool
//! does, and a compile writes the outputs its task declared - a compiled
//! catalog's archive, an interface's nib, a string catalog's per-language
//! strings. Their contents only matter at run time, to a bundle that carries
//! them; a compile needs the files to exist.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use crate::{Error, Result};

/// The tools SwiftBuild spawns by bare name for a package's resources.
pub const TOOLS: [&str; 3] = ["actool", "ibtool", "xcstringstool"];

/// Install one stub per tool in the package root: a script that answers as
/// `program` tells it to, under the tool's own name.
///
/// A stub that is already there is left standing. Writing in place truncates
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
            format!(
                "#!/bin/sh\nexec {} __resource-tool {tool} \"$@\"\n",
                program.display()
            ),
        )?;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

/// Install the stubs in every checkout of a build's SourcePackages. A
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

/// Answer one tool's invocation: `xtool __resource-tool actool --version ...`.
pub fn run(tool: &str, args: &[String]) -> Result<()> {
    match tool {
        "actool" | "ibtool" | "xcstringstool" => {}
        other => return Err(Error::msg(format!("no resource tool answers as {other}"))),
    }
    if args.iter().any(|arg| arg == "--version") {
        print!("{}", version(tool));
        return Ok(());
    }
    // The Info.plist fragment every resource task is told to leave behind,
    // for bundle keys this build's Info.plist assembles without it.
    if let Some(path) = value(args, "--output-partial-info-plist") {
        std::fs::write(path, EMPTY_PLIST)?;
    }
    match tool {
        "actool" => catalog(args),
        "ibtool" => interface(args),
        _ => strings(args),
    }
}

/// The argument after `flag`, as the tool was given it.
fn value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.iter()
        .position(|arg| arg == flag)
        .and_then(|index| args.get(index + 1))
        .map(String::as_str)
}

/// An asset catalog's compile: the archive the task declares, in the
/// directory it was told to write, and the dependency file naming what the
/// catalog was built from - the link task reads it, and fails on its absence.
fn catalog(args: &[String]) -> Result<()> {
    let Some(dir) = value(args, "--compile") else {
        return Ok(());
    };
    std::fs::create_dir_all(dir)?;
    std::fs::write(Path::new(dir).join("Assets.car"), "")?;
    if let Some(path) = value(args, "--export-dependency-info") {
        // The build system reads this file in llbuild's binary dep-info
        // format: records of (opcode, NUL-terminated operand), the version
        // record first, the whole file NUL-terminated. An empty file fails
        // that parser and fails the task, so write the smallest valid one:
        // a producer version and no dependencies to track.
        std::fs::write(path, b"\0actool-15.4\0")?;
    }
    // The symbols task names its generated files with these flags; the
    // module's Swift compile lists the Swift source among its inputs, so
    // leave a compilable file at every path. A catalog that names no
    // symbols compiles to a source with no declarations.
    for flag in [
        "--generate-swift-asset-symbols",
        "--generate-objc-asset-symbols",
        "--generate-asset-symbol-index",
        "--generate-asset-symbol-backwards-deployment-support",
    ] {
        let Some(path) = value(args, flag) else {
            continue;
        };
        if let Some(parent) = Path::new(path).parent() {
            std::fs::create_dir_all(parent)?;
        }
        let source = matches!(
            Path::new(path).extension().and_then(|ext| ext.to_str()),
            Some("swift") | Some("h")
        );
        std::fs::write(
            path,
            if source {
                "// xtool: no asset symbols.\n"
            } else {
                "{}"
            },
        )?;
    }
    Ok(())
}

/// An interface's compile: a nib for a xib, a directory of plists for a
/// storyboard. The task's declared output is the file it names.
fn interface(args: &[String]) -> Result<()> {
    let Some(out) = value(args, "--compile") else {
        return Ok(());
    };
    let path = Path::new(out);
    if path.extension().is_some_and(|ext| ext == "storyboardc") {
        std::fs::create_dir_all(path)?;
        std::fs::write(path.join("Info.plist"), EMPTY_PLIST)?;
        std::fs::write(path.join("PkgInfo"), "ibTO")?;
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, "")?;
    Ok(())
}

/// A string catalog's compile: one `.strings` per language the catalog
/// declares, in the layouts Xcode's naming has for them. The dry run is a
/// probe: it reads the catalog and writes nothing. The symbol generation is
/// a different verb: the module's compile lists the Swift source it names,
/// so leave a compilable file at that path.
fn strings(args: &[String]) -> Result<()> {
    let Some(dir) = value(args, "--output-directory") else {
        return Ok(());
    };
    if args.iter().any(|arg| arg == "--dry-run") {
        return Ok(());
    }
    if args.iter().any(|arg| arg == "generate-symbols") {
        // The task names its output after the catalog, in the directory it
        // was given. A catalog whose code uses no symbols compiles to a
        // source with no declarations.
        for input in args.iter().filter(|arg| arg.ends_with(".xcstrings")) {
            let base = Path::new(input.as_str())
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            std::fs::create_dir_all(dir)?;
            std::fs::write(
                Path::new(dir).join(format!("GeneratedStringSymbols_{base}.swift")),
                "// xtool: no string symbols.\n",
            )?;
        }
        return Ok(());
    }
    for input in args.iter().filter(|arg| arg.ends_with(".xcstrings")) {
        let catalog: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(input)?)
            .map_err(|e| Error::msg(format!("{input} is not readable: {e}")))?;
        let base = Path::new(input.as_str())
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        for language in languages(&catalog) {
            let lproj = Path::new(dir).join(format!("{language}.lproj"));
            std::fs::create_dir_all(&lproj)?;
            std::fs::write(lproj.join(format!("{base}.strings")), "")?;
            std::fs::write(
                Path::new(dir).join(format!("{base}.{language}.strings")),
                "",
            )?;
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

/// The tool's own version probe answer, in the format the probe asks for.
///
/// The build decodes the answer into its own record, not into a free dict:
/// it looks for a dict keyed by the tool's name - `com.apple.actool.version`
/// for the tool standing as `actool` - and reads the two versions under it.
/// An answer carrying the keys the old tool printed (`productVersion` and
/// friends) is a record it cannot find, and the package build dies with
/// "Failed to decode version info". A string catalog's tool is not probed
/// this way, so it answers a plain line.
fn version(tool: &str) -> String {
    match tool {
        "xcstringstool" => "xcstringstool version 15.4 (15F31d)\n".to_owned(),
        _ => format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>com.apple.{tool}.version</key>
	<dict>
		<key>bundle-version</key>
		<string>15.4</string>
		<key>short-bundle-version</key>
		<string>15.4</string>
	</dict>
</dict>
</plist>
"#
        ),
    }
}

/// The partial Info.plist a resource compile leaves for the bundle's plist.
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
        let dir = std::env::temp_dir().join(format!("xtool-res-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        dir
    }

    #[test]
    fn install_leaves_an_executable_stub_per_tool() {
        let root = temp("install");
        install(&root, Path::new("/bin/xtool")).expect("installs");
        for tool in TOOLS {
            let file = root.join(tool);
            assert!(file.is_file(), "{tool}");
            let mode = std::fs::metadata(&file).expect("meta").permissions().mode();
            assert_eq!(mode & 0o111, 0o111, "{tool} is not executable");
            let text = std::fs::read_to_string(&file).expect("text");
            assert!(
                text.contains(&format!("__resource-tool {tool}")),
                "stub names its tool: {text}"
            );
        }
    }

    #[test]
    fn an_installed_stub_stands_through_the_next_install() {
        let root = temp("keep");
        install(&root, Path::new("/bin/xtool")).expect("installs");
        let file = root.join("actool");
        std::fs::write(&file, "kept").expect("replaced");
        install(&root, Path::new("/bin/other")).expect("installs again");
        // A rewrite truncates the stub first: a build's tool probe that
        // lands in that window fails the spawn. The stub is left standing.
        assert_eq!(std::fs::read_to_string(&file).expect("text"), "kept");
    }

    #[test]
    fn a_catalog_compile_writes_its_declared_outputs() {
        let dir = temp("catalog");
        let out = dir.join("out");
        let plist = dir.join("partial.plist");
        let deps = dir.join("deps");
        run(
            "actool",
            &[
                "--compile".to_owned(),
                out.display().to_string(),
                "--output-partial-info-plist".to_owned(),
                plist.display().to_string(),
                "--export-dependency-info".to_owned(),
                deps.display().to_string(),
            ],
        )
        .expect("answers");
        assert!(out.join("Assets.car").is_file());
        assert!(plist.is_file());
        // The link task reads the dependency file in llbuild's binary
        // dep-info format: a version record first, NUL-terminated operands,
        // NUL-terminated file. An empty file fails that parser.
        assert_eq!(std::fs::read(&deps).expect("read deps"), b"\0actool-15.4\0");
    }

    #[test]
    fn a_symbols_task_leaves_sources_where_the_compile_looks() {
        let dir = temp("symbols");
        let swift = dir.join("DerivedSources/GeneratedAssetSymbols.swift");
        let index = dir.join("symindex");
        run(
            "actool",
            &[
                "--compile".to_owned(),
                dir.join("out").display().to_string(),
                "--generate-swift-asset-symbols".to_owned(),
                swift.display().to_string(),
                "--generate-asset-symbol-index".to_owned(),
                index.display().to_string(),
            ],
        )
        .expect("answers");
        // The module's Swift compile lists the generated source as an input,
        // in a directory that does not exist until the tool makes it.
        assert!(swift.is_file());
        assert!(index.is_file());
    }

    #[test]
    fn a_string_symbols_task_leaves_the_source_the_compile_lists() {
        let dir = temp("stringsymbols");
        let catalog = dir.join("Localizable.xcstrings");
        std::fs::write(&catalog, r#"{"sourceLanguage":"en","version":"1.0"}"#).expect("write");
        let out = dir.join("DerivedSources");
        run(
            "xcstringstool",
            &[
                "generate-symbols".to_owned(),
                "--language".to_owned(),
                "swift".to_owned(),
                "--output-directory".to_owned(),
                out.display().to_string(),
                catalog.display().to_string(),
            ],
        )
        .expect("answers");
        // The task names its output after the catalog; the module's compile
        // lists that source among its inputs.
        assert!(out
            .join("GeneratedStringSymbols_Localizable.swift")
            .is_file());
    }

    #[test]
    fn a_string_catalog_compile_writes_one_strings_per_language() {
        let dir = temp("strings");
        let catalog = dir.join("Localizable.xcstrings");
        std::fs::write(
            &catalog,
            r#"{"sourceLanguage":"en","strings":{"hello":{"localizations":{"de":{},"fr":{}}}},"version":"1.0"}"#,
        )
        .expect("write");
        let out = dir.join("out");
        run(
            "xcstringstool",
            &[
                "compile".to_owned(),
                "--output-directory".to_owned(),
                out.display().to_string(),
                catalog.display().to_string(),
            ],
        )
        .expect("answers");
        for language in ["en", "de", "fr"] {
            assert!(
                out.join(format!("{language}.lproj"))
                    .join("Localizable.strings")
                    .is_file(),
                "{language}"
            );
        }
        // A dry run is a probe: it writes nothing.
        std::fs::remove_dir_all(&out).expect("clean");
        run(
            "xcstringstool",
            &[
                "compile".to_owned(),
                "--dry-run".to_owned(),
                "--output-directory".to_owned(),
                out.display().to_string(),
                catalog.display().to_string(),
            ],
        )
        .expect("probes");
        assert!(!out.exists());
    }

    #[test]
    fn the_version_probe_answers_the_record_the_build_decodes() {
        // The build decodes the answer as a record keyed by the tool's name,
        // carrying the two versions it reads. An answer without them dies at
        // the probe: "Failed to decode version info".
        for tool in ["actool", "ibtool"] {
            let answer = version(tool);
            assert!(
                answer.contains(&format!("<key>com.apple.{tool}.version</key>")),
                "{tool} names its own record: {answer}"
            );
            assert!(answer.contains("<key>bundle-version</key>"), "{tool}");
            assert!(answer.contains("<key>short-bundle-version</key>"), "{tool}");
        }
    }
}
