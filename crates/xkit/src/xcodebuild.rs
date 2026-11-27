//! Building a real `.xcodeproj`: every target a build needs, in dependency
//! order, on Linux.
//!
//! Xcode builds a project by walking its targets, and so does this. What a
//! target is decides what happens: an app compiles its sources, links its
//! binary and assembles its bundle; a static library compiles and archives; a
//! legacy target runs the tool the project names (meson, ninja, a kernel
//! `make`); an aggregate runs its script phases. Dependencies are built first,
//! in this project and in a nested `.xcodeproj`, so an app finds the archives
//! its frameworks phase names and the app extensions its copy phase embeds.
//!
//! The compilers are the toolchain's own, and the SDK bundle's `swift-sdk.json`
//! and `toolset.json` name the SDK, the search paths, the linker and the
//! librarian, so a build reads the same files SwiftPM's `--swift-sdk` reads.
//! Script phases run under the environment Xcode hands them — the settings
//! table, the build's directories, and a `PATH` carrying the toolchain behind
//! an `xcrun` that answers for it — which is what lets a project's own scripts
//! run unmodified.
//!
//! The build's tools are the names xtool answers for itself: an asset
//! catalog is compiled by spawning `actool`, a Metal source
//! by spawning `metal`, the modules `metallib` links into the bundle's
//! `.metallib`, an interface file by spawning `ibtool`, which compiles a
//! storyboard to a `.storyboardc` and a xib to a `.nib` ([`crate::ibtool`]).
//! A step is a spawn of the tool, not a handler of its own, and any program
//! can run the same tool from a shell. Nothing is faked: a build that needs
//! a tool the host does not carry stops rather than shipping an empty
//! product. `actool`, `metal`, `metallib`, `ibtool`, `xcstringstool` and
//! `genstrings` are implemented here for real, from measured bytes.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;

use plist::{Dictionary, Value};
use serde::Deserialize;

use crate::buildcache::{self, BuildCache};
use crate::intents;
use crate::pack::{self, AppBundle};
use crate::pbxproj::{
    self, Dependency, FileType, Link, Phase, Project, Requirement, Resource, Rule, Settings,
    Source, Target, TargetKind,
};
use crate::plistx::{dict_with, DictExt};
use crate::resourcetools;
use crate::sdk::SdkPaths;
use crate::{toolchain, Error, Result};

/// The flags one target's compiles and links read for its Swift packages.
#[derive(Debug, Default)]
struct PackageFlags {
    /// Directories of `.swiftmodule` files, for Swift compiles.
    modules: Vec<PathBuf>,
    /// Directories of C headers, for both languages.
    includes: Vec<PathBuf>,
    /// Module maps that name the packages' C targets.
    module_maps: Vec<PathBuf>,
    /// Static products, linked by path.
    archives: Vec<PathBuf>,
    /// The directory dynamic products are searched in.
    lib_dirs: Vec<PathBuf>,
    /// Dynamic products, linked by name.
    libs: Vec<String>,
    /// Dynamic products, embedded in the bundle's `Frameworks`.
    dylibs: Vec<PathBuf>,
    /// The directories binary-target frameworks are searched in.
    framework_dirs: Vec<PathBuf>,
    /// Binary-target frameworks: linked by name, embedded as bundles.
    frameworks: Vec<PathBuf>,
    /// The objects behind the package's dynamic products: the build mirrors
    /// them into the product directory, and an app binary binds their code
    /// statically, as the toolchain's linker writes no export trie for iOS.
    objects: Vec<PathBuf>,
}

/// One package's build: its product directory, the scratch the build wrote
/// (which holds its generated module maps), the module maps its sources
/// carry, and the products in it.
struct PackageBuild {
    dir: PathBuf,
    scratch: PathBuf,
    maps: Vec<PathBuf>,
    products: BTreeSet<String>,
}

/// The pins of the workspace a project belongs to, by package identity: the
/// state each carries, `revision` and `version` together. Xcode keeps the
/// shared resolved file in the workspace, next to the project for a
/// single-project workspace, one level up for a multi-project one, and the
/// state answers both halves of a resolution: the `revision` a checkout moves
/// to, and the `version` that answers a manifest's range.
fn resolved_pins(project: &Project) -> Vec<(String, serde_json::Value)> {
    let dir = project.project_dir();
    let mut files = vec![dir.join("project.xcworkspace")];
    if let Some(parent) = dir.parent() {
        files.extend(
            std::fs::read_dir(parent)
                .into_iter()
                .flatten()
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.extension().is_some_and(|x| x == "xcworkspace")),
        );
    }
    for workspace in files {
        let file = workspace.join("xcshareddata/swiftpm/Package.resolved");
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        let Ok(root) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        let Some(pins) = root.get("pins").and_then(serde_json::Value::as_array) else {
            continue;
        };
        return pins
            .iter()
            .filter_map(|pin| {
                let identity = pin.get("identity")?.as_str()?.to_owned();
                Some((identity, pin.get("state").cloned().unwrap_or_default()))
            })
            .collect();
    }
    Vec::new()
}

/// The commits of the workspace's pins, by package identity.
fn load_pins(project: &Project) -> BTreeMap<String, String> {
    resolved_pins(project)
        .into_iter()
        .filter_map(|(identity, state)| {
            Some((identity, state.get("revision")?.as_str()?.to_owned()))
        })
        .collect()
}

/// The workspace's pins written over one package's resolved file: every
/// identity the two files share takes the workspace's state, so the package
/// resolves its dependencies to the versions the workspace resolved - the
/// versions Xcode's one graph gave every package. A pin the workspace has no
/// answer for is dropped: Xcode reads no dependency's own resolved file, and
/// a dependency missing from the workspace's is one no product of the app
/// reaches - lottie-ios pins airbnb/swift 1.0.6 for its format plugin, a
/// manifest that refuses to load on Linux - so it resolves afresh, as the
/// package's own root build would. Whether any pin moved.
fn merge_pin_states(
    value: &mut serde_json::Value,
    states: &BTreeMap<String, serde_json::Value>,
) -> bool {
    let Some(pins) = value
        .get_mut("pins")
        .and_then(serde_json::Value::as_array_mut)
    else {
        return false;
    };
    let before = pins.len();
    pins.retain(|pin| {
        pin.get("identity")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|identity| states.contains_key(identity))
    });
    let mut changed = pins.len() != before;
    for pin in pins {
        let Some(state) = pin
            .get("identity")
            .and_then(serde_json::Value::as_str)
            .and_then(|identity| states.get(identity))
        else {
            continue;
        };
        if pin.get("state") == Some(state) {
            continue;
        }
        pin["state"] = state.clone();
        changed = true;
    }
    changed
}

/// The version of a tag name: its last run of digits and dots, so `v1.2.0`
/// and `prefix-1.3.0` read as `1.2.0` and `1.3.0`.
fn tag_version(tag: &str) -> Option<Vec<u64>> {
    let runs = tag
        .split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .filter(|run| run.contains(|c: char| c.is_ascii_digit()))
        .map(|run| {
            run.trim_matches('.')
                .split('.')
                .map(|part| part.parse::<u64>().unwrap_or(0))
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    runs.into_iter().max()
}

/// The highest tag a requirement allows, the way a version requirement picks
/// a release. A requirement is a half-open range of versions; an exact one is
/// a range of one, so its tag must match the version itself.
fn pick_tag(tags: &[String], requirement: &Requirement) -> Option<String> {
    let (floor, ceiling) = match requirement {
        Requirement::Exact(version) => {
            let mut ceiling = version_parts(version);
            ceiling.resize(3, 0);
            ceiling[2] += 1;
            (version_parts(version), ceiling)
        }
        Requirement::UpToNextMajor(version) | Requirement::UpToNextMinor(version) => {
            let mut parts = version_parts(version);
            parts.resize(3, 0);
            let floor = version_parts(version);
            let ceiling = match requirement {
                Requirement::UpToNextMajor(_) => vec![parts[0] + 1, 0, 0],
                _ => vec![parts[0], parts[1] + 1, 0],
            };
            (floor, ceiling)
        }
        _ => return None,
    };
    tags.iter()
        .filter_map(|tag| tag_version(tag).map(|version| (version, tag.clone())))
        .filter(|(version, _)| *version >= floor && *version < ceiling)
        .max_by(|(left, _), (right, _)| left.cmp(right))
        .map(|(_, tag)| tag)
}

/// A version name as numbers, missing parts read as zero.
fn version_parts(version: &str) -> Vec<u64> {
    version
        .trim_start_matches('v')
        .split('.')
        .map(|part| part.parse::<u64>().unwrap_or(0))
        .collect()
}

/// Every `<name>.xcframework` under a directory: SwiftPM unpacks a binary
/// target's artifact into the build's `artifacts` tree, at a depth the
/// package's layout decides.
fn find_xcframeworks(dir: &Path, name: &str, out: &mut Vec<PathBuf>) {
    let mut all = Vec::new();
    find_xcframeworks_all(dir, &mut all);
    out.extend(
        all.into_iter()
            .filter(|path| path.file_stem().is_some_and(|s| s == name)),
    );
}

/// Every `*.xcframework` under a directory: SwiftPM unpacks a binary
/// target's artifact into the build's `artifacts` tree, at a depth the
/// package's layout decides.
fn find_xcframeworks_all(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        // A zip made in the Finder carries `__MACOSX`, its files' resource
        // forks under the same names: iTransmissionFramework's artifact has
        // a `__MACOSX/iTransmissionFramework.xcframework` of `._` files,
        // which is no framework. SwiftPM reads past it.
        if !path.is_dir() || entry.file_name() == "__MACOSX" {
            continue;
        }
        if path.extension().is_some_and(|e| e == "xcframework") {
            out.push(path);
        } else {
            find_xcframeworks_all(&path, out);
        }
    }
}

/// The archives a built slice carries for the link: the one named for the
/// catalog, and when that is absent every archive in the slice, named as
/// the slice ships them. libcore's slice carries `libcore_ffi.a`, the
/// C library's name, not the product's.
fn slice_archives(slice: &Path, stem: &str) -> Vec<PathBuf> {
    let named = slice.join(format!("{stem}.a"));
    if named.is_file() {
        return vec![named];
    }
    std::fs::read_dir(slice)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.is_file() && path.extension().is_some_and(|e| e == "a"))
                .collect()
        })
        .unwrap_or_default()
}

/// The workspace beside a project, when the build runs in one: Xcode opens
/// the `NAME.xcworkspace` that shares a project's directory.
/// The workspace that owns a project, when it has one. Xcode's workspace
/// sits beside the `.xcodeproj` it lists, and an app's project can sit a
/// directory deeper than the workspace: `App.xcworkspace` opens the
/// project at `App/App.xcodeproj` from the repository's root,
/// a directory above the project file. Xcode opens the workspace the user
/// picks, and resolves the project from it; walking up from the project
/// answers the same pairing, and one app's workspace beside its project is
/// found at the first step, the way it always was.
fn workspace_dir(project: &Project) -> Option<PathBuf> {
    let name = format!("{}.xcworkspace", project.name());
    project
        .project_dir()
        .parent()?
        .ancestors()
        .map(|dir| dir.join(&name))
        .find(|dir| dir.is_dir())
}

fn module_maps(scratch: &Path) -> Vec<PathBuf> {
    let mut maps = Vec::new();
    let intermediates = scratch.join("out/Intermediates.noindex");
    for entry in std::fs::read_dir(&intermediates)
        .into_iter()
        .flatten()
        .flatten()
    {
        let dir = entry.path();
        if dir.is_dir()
            && entry
                .file_name()
                .to_string_lossy()
                .starts_with("GeneratedModuleMaps")
        {
            for map in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                let map = map.path();
                if map.extension().is_some_and(|ext| ext == "modulemap") {
                    maps.push(map);
                }
            }
        }
    }
    // The native build system writes one map per C target into the target's
    // build directory under the triple's configuration, and one for a Swift
    // target's Objective-C interface into its `include`, beside the
    // `<Module>-Swift.h` it names: the map an app's own generated header
    // reaches through `@import MarqueeLabel;`.
    for config in std::fs::read_dir(scratch.join(toolchain::IOS_TRIPLE))
        .into_iter()
        .flatten()
        .flatten()
    {
        for target in std::fs::read_dir(config.path())
            .into_iter()
            .flatten()
            .flatten()
        {
            for map in [
                target.path().join("module.modulemap"),
                target.path().join("include/module.modulemap"),
            ] {
                if map.is_file() {
                    maps.push(map);
                }
            }
        }
    }
    maps.sort();
    maps
}

/// The module a module map defines: its first `module <name>` declaration,
/// `framework module` included. A dependency built for two packages leaves
/// the same module in both scratches, and clang defines a module once.
fn module_map_name(map: &Path) -> Option<String> {
    let text = std::fs::read_to_string(map).ok()?;
    for line in text.lines() {
        for keyword in ["framework module", "module"] {
            let Some(rest) = line.trim().strip_prefix(keyword) else {
                continue;
            };
            // The keyword is one word: `module-map` and `module-blocklist`
            // are not declarations.
            if !rest.starts_with([' ', '\t', '{', ':']) {
                continue;
            }
            let name = rest.trim().split([' ', '\t', '{', ':']).next()?;
            if !name.is_empty() {
                return Some(name.to_owned());
            }
        }
    }
    None
}

/// The directories a module map's umbrella hangs its headers in. Sources
/// include a C target's umbrella as `Name/Header.h` - one pod's includes
/// `<KitCore/KitCore.h>` - and an angle include answers only from
/// a search path, so the directory the module name hangs in joins the
/// importer's: the header search path Xcode's SwiftPM integration hands a
/// package target's dependents. An umbrella header sits in the module's own
/// directory, one below that; an umbrella directory hangs its name in (or
/// holds the headers itself) and is the search path.
fn public_header_dirs(map: &Path) -> Vec<PathBuf> {
    // A map that names no umbrella the tree carries carries no public
    // headers, and opens no search path. clang reads the module map in a
    // `-I` directory as that directory's own: MediaKit's template beside a
    // binary xcframework declares a module the checkout cannot build, and
    // shadows the framework bundle's real map. The bundle's map, answered
    // from `-F`, is the module's only home.
    if umbrella_dir(map).is_none() {
        return Vec::new();
    }
    let Ok(text) = std::fs::read_to_string(map) else {
        return Vec::new();
    };
    let base = map.parent().unwrap_or(Path::new("."));
    let mut dirs = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed
            .strip_prefix("umbrella header")
            .or_else(|| trimmed.strip_prefix("umbrella"))
        else {
            continue;
        };
        let Some(rest) = rest.trim_start().strip_prefix('"') else {
            continue;
        };
        let Some(end) = rest.find('"') else {
            continue;
        };
        let path = Path::new(&rest[..end]).to_path_buf();
        let path = if path.is_absolute() {
            path
        } else {
            base.join(path)
        };
        let dir = if path.is_dir() {
            path
        } else {
            match path.parent().and_then(|p| p.parent()) {
                Some(dir) if dir.is_dir() => dir.to_path_buf(),
                _ => continue,
            }
        };
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

/// The directory a scratch build's products for one configuration live in.
/// The swift-build backend writes them under `out/Products`, named by the
/// configuration, platform and architecture (`Release-iphoneos-arm64`), and
/// mirrors them in a directory named for the configuration alone; a plain
/// SwiftPM build names its directory by the SDK's triple.
/// Whether `dir` holds the native build of `product`, as a `swift package
/// describe --type json` answer names its targets: each source target's
/// objects in `<name>.build` (or its C99 name's). A product of binary
/// targets alone is answered by its artifacts, not here.
fn native_targets_built(describe: &serde_json::Value, dir: &Path, product: &str) -> bool {
    let Some(entry) = describe["products"]
        .as_array()
        .and_then(|list| list.iter().find(|p| p["name"] == product))
    else {
        return false;
    };
    let targets = describe["targets"].as_array().cloned().unwrap_or_default();
    let sources: Vec<&serde_json::Value> = entry["targets"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|name| targets.iter().find(|t| t["name"] == *name))
        .filter(|target| target["type"] != "binary")
        .collect();
    !sources.is_empty()
        && sources.iter().all(|target| {
            [&target["name"], &target["c99name"]]
                .into_iter()
                .filter_map(|n| n.as_str())
                .any(|n| dir.join(format!("{n}.build")).is_dir())
        })
}

/// How `swift build` is asked for `product`, as a `swift package describe
/// --type json` answer declares it: an automatic library product as each of
/// its buildable targets (`--target`), anything else by name (`--product`).
/// A product the answer does not name is asked for by name, and SwiftPM
/// reports what it lacks.
fn build_selectors(describe: &serde_json::Value, product: &str) -> Vec<(&'static str, String)> {
    let entry = describe["products"]
        .as_array()
        .and_then(|list| list.iter().find(|p| p["name"] == product));
    let automatic = entry.is_some_and(|p| {
        p["type"]["library"]
            .as_array()
            .is_some_and(|kinds| kinds.iter().any(|k| k == "automatic"))
    });
    if !automatic {
        return vec![("--product", product.to_owned())];
    }
    let targets = describe["targets"].as_array().cloned().unwrap_or_default();
    entry
        .and_then(|p| p["targets"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|name| targets.iter().find(|t| t["name"] == *name))
        .filter(|target| {
            !matches!(
                target["type"].as_str(),
                Some("binary" | "system-target" | "test" | "plugin")
            )
        })
        .filter_map(|target| target["name"].as_str())
        .map(|name| ("--target", name.to_owned()))
        .collect()
}

/// Whether a `swift package describe --type json` answer declares targets,
/// all of them binary: a package of prebuilt XCFrameworks, with no source a
/// build compiles.
fn all_binary_targets(describe: &serde_json::Value) -> bool {
    describe["targets"].as_array().is_some_and(|targets| {
        !targets.is_empty() && targets.iter().all(|target| target["type"] == "binary")
    })
}

fn product_dir(scratch: &Path, configuration: toolchain::Configuration) -> Result<PathBuf> {
    let name = configuration.as_str();
    let mirror = scratch.join(name);
    if mirror.is_dir() {
        return Ok(mirror);
    }
    for entry in std::fs::read_dir(scratch.join("out/Products"))
        .into_iter()
        .flatten()
        .flatten()
    {
        let path = entry.path();
        let stem = entry.file_name().to_string_lossy().to_ascii_lowercase();
        // A simulator build's name carries `iphonesimulator`, a platform
        // with its own directory.
        if path.is_dir()
            && stem.starts_with(name)
            && stem.contains("iphoneos")
            && !stem.contains("simulator")
        {
            return Ok(path);
        }
    }
    for entry in std::fs::read_dir(scratch)
        .map_err(|e| Error::msg(format!("{}: {e}", scratch.display())))?
        .flatten()
    {
        let path = entry.path();
        let stem = entry.file_name().to_string_lossy().into_owned();
        // The iOS SDK's directory is named by its triple; a simulator build's
        // name ends in `-simulator` and answers for a different platform.
        if path.is_dir() && stem.contains("apple-ios") && !stem.contains("simulator") {
            let dir = path.join(name);
            if dir.is_dir() {
                return Ok(dir);
            }
        }
    }
    Err(Error::msg(format!(
        "{} has no {name} directory for an iOS build",
        scratch.display()
    )))
}

/// The compiler drivers one build runs.
pub struct Tools {
    pub swiftc: PathBuf,
    pub clang: PathBuf,
    /// The toolchain's bin directory: what a script's `PATH` is given.
    pub toolchain_bin: PathBuf,
}

impl Tools {
    /// swiftc and clang from the Swift toolchain.
    pub fn find() -> Result<Tools> {
        let swift = toolchain::swift_binary()?;
        let resolved = std::fs::canonicalize(&swift).unwrap_or_else(|_| swift.clone());
        let bin = resolved.parent().unwrap_or(Path::new("")).to_path_buf();
        Ok(Tools {
            swiftc: toolchain::driver(&swift, "swiftc")?,
            clang: toolchain::driver(&swift, "clang")?,
            toolchain_bin: bin,
        })
    }
}

/// What a build runs on: the target to build, the configuration, the SDK it
/// compiles against and the directory it writes to.
pub struct Request<'a> {
    pub target: Target<'a>,
    pub configuration: Option<String>,
    pub sdk: &'a SdkPaths,
    pub out_dir: &'a Path,
    pub tools: &'a Tools,
    /// The architecture to build, over the first the target's `ARCHS` names.
    pub arch: Option<String>,
    /// The program the build's tools spawn as: `xtool actool`,
    /// `xtool metal`, `xtool metallib`, `xtool ibtool`. Absent runs the
    /// same tool code in process, which is what a library user does.
    pub tool_program: Option<PathBuf>,
}

/// The flags `xcodebuild` takes a value after. A flag the frontend does not
/// carry is consumed with its value, so the action is not mistaken for one.
const XCODEBUILD_FLAGS: [&str; 16] = [
    "-project",
    "-workspace",
    "-target",
    "-scheme",
    "-configuration",
    "-sdk",
    "-arch",
    "-derivedDataPath",
    "-destination",
    "-archivePath",
    "-jobs",
    "-xcconfig",
    "-toolchain",
    "-resultBundlePath",
    "-authenticationKeyPath",
    "-authenticationKeyID",
];

/// What an `xcodebuild` command line asks for: the frontend's parsing,
/// where the tests reach it.
#[derive(Debug, PartialEq, Eq)]
pub struct XcodebuildPlan {
    /// The action the command names; `build` when it names none.
    pub action: XcodebuildAction,
    /// The project `-project` names; the one in this directory when absent.
    pub project: Option<PathBuf>,
    /// The target `-target` names, falling back to `-scheme`.
    pub target: Option<String>,
    /// The configuration `-configuration` names.
    pub configuration: Option<String>,
    /// Where the products go: `-derivedDataPath`'s `Build/Products`.
    pub out: PathBuf,
    /// The architecture `-arch` names.
    pub arch: Option<String>,
    /// The SDK version `-sdk` names: `iphoneos6.1` asks for 6.1.
    pub sdk_version: Option<String>,
}

/// The action an `xcodebuild` command names.
#[derive(Debug, PartialEq, Eq)]
pub enum XcodebuildAction {
    /// `build`, and `archive`: a build that zips the bundle as an .ipa too.
    Build {
        /// `archive` packages the bundle as an .ipa.
        ipa: bool,
        /// `-allowProvisioningUpdates` signs.
        sign: bool,
    },
    /// `clean`: the products the build wrote are removed.
    Clean,
    /// `list`: the project's targets.
    List,
    /// `showBuildSettings`: one target's settings.
    ShowSettings,
}

/// Read `xcodebuild`'s command line: Xcode's flags, xtool's build. A flag
/// this host cannot honor - a simulator SDK, a setting override, a test
/// action - fails the command by name, so a script learns what the build
/// does not do instead of watching it pretend.
pub fn xcodebuild_plan(args: &[String]) -> Result<XcodebuildPlan> {
    let flag = |name: &str| {
        args.iter()
            .position(|arg| arg == name)
            .and_then(|index| args.get(index + 1))
            .map(String::as_str)
    };
    // Xcode opens one project or one workspace. A workspace's build runs in
    // the app project its scheme names: `-workspace Foo.xcworkspace
    // -scheme Foo` builds `Foo.xcodeproj`, and the `Pods` project the same
    // workspace lists opens with the build beside it, as any workspace's
    // members do, its pods building as the app's dependencies.
    let project = match (flag("-project"), flag("-workspace")) {
        (Some(_), Some(_)) => {
            return Err(Error::msg(
                "xcodebuild: -project and -workspace name two roots: give one",
            ))
        }
        (Some(project), None) => Some(PathBuf::from(project)),
        (None, Some(workspace)) => Some(pbxproj::project_in_workspace(
            Path::new(workspace),
            flag("-scheme"),
            flag("-target"),
        )?),
        (None, None) => None,
    };
    if let Some(setting) = args
        .iter()
        .find(|arg| !arg.starts_with('-') && arg.contains('='))
    {
        return Err(Error::msg(format!(
            "xcodebuild: the setting override {setting} is not carried: \
             the build reads the project's settings alone"
        )));
    }
    let sdk = flag("-sdk").unwrap_or("iphoneos");
    if !sdk.starts_with("iphoneos") {
        return Err(Error::msg(format!(
            "xcodebuild: -sdk {sdk} is not carried: this host builds iPhoneOS apps"
        )));
    }
    let mut arch = None;
    for named in args
        .windows(2)
        .filter(|pair| pair[0] == "-arch")
        .map(|pair| pair[1].as_str())
    {
        if !matches!(named, "arm64" | "armv7" | "armv7s") {
            return Err(Error::msg(format!(
                "xcodebuild: -arch {named} is not carried: this host builds arm64, armv7 and armv7s"
            )));
        }
        if arch.is_some() {
            return Err(Error::msg(
                "xcodebuild: one -arch per build; a universal binary is not carried",
            ));
        }
        arch = Some(named.to_owned());
    }
    let sdk_version = sdk
        .strip_prefix("iphoneos")
        .filter(|version| !version.is_empty())
        .map(str::to_owned);
    // The action is the command's first word that is no flag and no flag's
    // value; xcodebuild builds when it names none.
    let mut action: Option<&str> = None;
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        index += 1;
        if arg == "-list" {
            action = Some("list");
            continue;
        }
        if arg.starts_with('-') {
            if XCODEBUILD_FLAGS.contains(&arg.as_str()) {
                index += 1;
            }
            continue;
        }
        if arg.contains('=') || action.is_some() {
            continue;
        }
        action = Some(arg);
    }
    let sign = args.iter().any(|arg| arg == "-allowProvisioningUpdates");
    let action = match action.unwrap_or("build") {
        "build" => XcodebuildAction::Build { ipa: false, sign },
        "archive" => XcodebuildAction::Build { ipa: true, sign },
        "clean" => XcodebuildAction::Clean,
        "list" => XcodebuildAction::List,
        "showBuildSettings" => XcodebuildAction::ShowSettings,
        other => {
            return Err(Error::msg(format!(
                "xcodebuild: the action {other} is not carried: this host \
                 builds, archives, cleans, lists and shows settings"
            )))
        }
    };
    Ok(XcodebuildPlan {
        action,
        project,
        target: flag("-target").or(flag("-scheme")).map(str::to_owned),
        configuration: flag("-configuration").map(str::to_owned),
        out: match flag("-derivedDataPath") {
            Some(dir) => Path::new(dir).join("Build").join("Products"),
            None => PathBuf::from("xtool"),
        },
        arch,
        sdk_version,
    })
}

/// One build's result.
pub struct Build {
    /// The `.app` bundle on disk, ready to be signed. `None` when the target
    /// built something no device installs by itself - an app extension lives
    /// inside an app - and [`Build::product`] names what it built.
    pub app: Option<AppBundle>,
    /// What the requested target built.
    pub product: PathBuf,
    /// What the build could not do, which the caller prints.
    pub warnings: Vec<String>,
}

/// The target triple a build compiles for: an architecture, a platform and the
/// deployment target, spelled the way the compilers want it.
pub fn triple(arch: &str, deployment_target: &str) -> String {
    format!("{arch}-apple-ios{deployment_target}")
}

/// The triple's spelling inside a framework bundle's `Modules`: the target
/// without its deployment version, the name Xcode gives the Swift module
/// file it writes there.
fn swift_target_stem(triple: &str) -> String {
    triple
        .trim_end_matches(|c: char| c.is_ascii_digit() || c == '.')
        .to_owned()
}

/// The arguments a package's build carries beyond the product it names: the
/// name of its package, and the Swift runtime libraries its links need.
///
/// The name: SwiftPM hands `-Xswiftc` flags to every target's compiler, and
/// swift-build's swiftC tasks run them on the frontend, where a package's
/// `package`-scoped sources - swift-protobuf's `FieldTag`, swift-collections'
/// internals - compile. The name cannot ride the swift-build toolset: its job
/// builder drops the `-Xfrontend -package-name` payload before the command
/// (measured on the swift-build backend), so a package's build reaches the
/// compiler unnamed and its `package`-scoped code fails.
///
/// The libraries: a package's Ld task runs the driver, and a driver links no
/// Swift runtime of its own - the toolset's `-Xlinker -l…` payload is filtered
/// on the way to that command the same way the name was (measured: a package's
/// dynamic product links with `-package-name`, the toolset's one
/// `-Xfrontend -enable-cross-import-overlays` pair, and no `-lswiftCore` at
/// all). Its Swift objects then pull the toolchain's compatibility archive,
/// whose references to `swift_once`, `swift_errorRetain` and
/// `_swift_stdlib_operatingSystemVersion` - all of them the runtime's - have
/// no answer, and the link dies. `-Xlinker` is `swift build`'s own channel to
/// every link, measured to reach it, and reaches no compile.
fn swift_package_args() -> Vec<String> {
    let mut args = [
        "-Xswiftc",
        "-package-name",
        "-Xswiftc",
        crate::sdk::SWIFT_PACKAGE_NAME,
    ]
    .map(str::to_owned)
    .to_vec();
    for lib in crate::sdk::swift_link_libraries() {
        args.push("-Xlinker".to_owned());
        args.push(format!("-l{lib}"));
    }
    args
}

/// `SWIFT_VERSION` names a language version; swiftc wants the major form:
/// "5.0" and "6.0" both name Swift 5 and 6, "4.2" stays 4.2, and "4.0"
/// names Swift 4, which swiftc spells "4" and refuses as "4.0". Xcode folds
/// every 5.x and 6.x mode onto its major version the same way, so a pod
/// that pins "5.2" compiles in Swift 5 mode.
pub fn language_version(setting: &str) -> &str {
    let version = setting.trim();
    match version.split_once('.') {
        Some((major, _)) if major == "5" || major == "6" => major,
        Some(("4", minor)) if minor != "2" => "4",
        _ => version,
    }
}

/// The compiler flags a `SWIFT_OPTIMIZATION_LEVEL` setting names. Xcode's
/// whole-module spellings name the module's compilation as well as its
/// optimization; the compilation half picks the compile's mode, and the
/// spelling answers to the plain level swiftc knows.
pub fn swift_optimization_flags(level: &str) -> Vec<String> {
    match level.trim() {
        "-Onone" => vec!["-Onone".to_owned()],
        // The legacy whole-module spelling is the plain level: the mode it
        // names is the compile's, not a flag of its own.
        "-O" | "-Owholemodule" | "-Osinglemodule" => vec!["-O".to_owned()],
        "-Osize" | "-OsizeWholeModule" => vec!["-Osize".to_owned()],
        "" => Vec::new(),
        other => vec![other.to_owned()],
    }
}

/// The modules a Swift source imports: `import M`, with access and
/// `@_exported` prefixes and `import struct M.T` type forms accepted, the
/// module taken as the last component of the dotted name.
fn swift_imports(text: &str) -> Vec<String> {
    let mut names = Vec::new();
    for line in text.lines() {
        let mut rest = line.trim_start();
        for prefix in [
            "@_exported ",
            "public ",
            "package ",
            "internal ",
            "private ",
            "fileprivate ",
        ] {
            if let Some(stripped) = rest.strip_prefix(prefix) {
                rest = stripped;
            }
        }
        let Some(mut module) = rest.strip_prefix("import ") else {
            continue;
        };
        module = module.trim_start();
        for keyword in [
            "struct ",
            "class ",
            "enum ",
            "func ",
            "protocol ",
            "typealias ",
            "var ",
            "let ",
        ] {
            if let Some(stripped) = module.strip_prefix(keyword) {
                module = stripped.trim_start();
            }
        }
        let path: String = module
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '.')
            .collect();
        if let Some(name) = path.split('.').next().filter(|name| !name.is_empty()) {
            names.push(name.to_owned());
        }
    }
    names
}

/// The Swift module name: the product name made into an identifier.
pub fn module_name(product: &str) -> String {
    let mut name = String::new();
    for c in product.chars() {
        name.push(if c.is_ascii_alphanumeric() || c == '_' {
            c
        } else {
            '_'
        });
    }
    if name.starts_with(|c: char| c.is_ascii_digit()) {
        name.insert(0, '_');
    }
    if name.is_empty() {
        return "App".to_owned();
    }
    name
}

/// The object file for one source: the stem names it, the hash of the full path
/// keeps two `util.c` files from writing over each other.
pub fn object_name(source: &Path) -> String {
    let stem = source
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in source.to_string_lossy().as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{stem}-{hash:016x}.o")
}

/// Whether a source of this kind is compiled with modules.
///
/// Xcode's `CLANG_ENABLE_MODULES` is "Enable Modules (C and Objective-C)", so
/// it covers C as well as Objective-C, and that is not a detail: a system
/// library's module map carries its `link` line - the SDK's `zlib.modulemap`
/// names `z`, `libxml2`'s names `xml2` - and clang writes an imported module's
/// library into the object file as a linker option. That is how one app's ends
/// up linked with `libz` and `libxml2` for the libarchive it links, when no
/// build setting of the app names either.
fn uses_modules(kind: FileType, enabled: bool) -> bool {
    enabled && matches!(kind, FileType::C | FileType::ObjC | FileType::ObjCxx)
}

/// GCC's optimization level as a clang flag. No setting leaves clang's default.
pub fn c_optimization(level: Option<&str>) -> Option<String> {
    match level?.trim() {
        "" => None,
        "fast" => Some("-Ofast".to_owned()),
        level => Some(format!("-O{level}")),
    }
}

/// The pixels one icon entry covers: `size` times the square of `scale`.
pub fn image_area(size: Option<&str>, scale: Option<&str>) -> u64 {
    let area = size
        .and_then(|size| size.split_once('x'))
        .and_then(|(width, height)| Some((width.parse::<u64>().ok()?, height.parse::<u64>().ok()?)))
        .map(|(width, height)| width * height)
        .unwrap_or(0);
    let scale = scale
        .and_then(|scale| scale.strip_suffix('x'))
        .and_then(|scale| scale.parse::<u64>().ok())
        .unwrap_or(1);
    area * scale * scale
}

/// The PNG to ship for the app icon: the largest image of the icon set inside
/// an asset catalog, as the set's own `Contents.json` describes it.
pub fn app_icon(catalog: &Path, name: &str) -> Result<Option<PathBuf>> {
    #[derive(Deserialize)]
    struct Set {
        images: Vec<Image>,
    }
    #[derive(Deserialize)]
    struct Image {
        filename: Option<String>,
        size: Option<String>,
        scale: Option<String>,
    }

    let dir = catalog.join(format!("{name}.appiconset"));
    let file = dir.join("Contents.json");
    let text = match std::fs::read_to_string(&file) {
        Ok(text) => text,
        // A catalog with no such set ships no icon.
        Err(_) => return Ok(None),
    };
    let set: Set = serde_json::from_str(&text)
        .map_err(|e| Error::msg(format!("cannot read {}: {e}", file.display())))?;
    Ok(set
        .images
        .into_iter()
        .filter(|image| image.filename.is_some())
        .max_by_key(|image| image_area(image.size.as_deref(), image.scale.as_deref()))
        .map(|image| dir.join(image.filename.unwrap_or_default())))
}

/// The framework of the `.xcframework` slice built for iOS on `arch`, as the
/// catalog's own Info.plist describes it: the directory to search for it and
/// its name, which for a library slice is the library's stem.
fn xcframework_slice(path: &Path, arch: &str) -> Result<(PathBuf, String)> {
    let (slice, library) = xcframework_library(path, arch)?;
    let name = library
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    Ok((slice, name))
}

/// The `.xcframework` slice built for iOS on `arch` and the library it
/// carries: `Name.framework`, or a library such as `libSPIRV.a`.
///
/// A slice is taken only as its entry describes it, and the catalog is
/// validated as it is read: an entry missing a key it must carry, a slice
/// directory the catalog promises but does not contain, and a catalog with no
/// iOS device slice at all each fail the build, naming what is missing. An
/// empty `SupportedPlatform` answers no platform, and a simulator slice is
/// not a device slice.
fn xcframework_library(path: &Path, arch: &str) -> Result<(PathBuf, PathBuf)> {
    let plist_path = path.join("Info.plist");
    let plist = plist::Value::from_file(&plist_path)
        .map_err(|e| Error::msg(format!("cannot read {}: {e}", plist_path.display())))?
        .into_dictionary()
        .ok_or_else(|| {
            Error::msg(format!(
                "{} is not a plist dictionary",
                plist_path.display()
            ))
        })?;
    // Xcode 16 renamed the list; a catalog written by an older one has the old key.
    let key = if plist.contains_key("AvailableLibraries") {
        "AvailableLibraries"
    } else {
        "libraries"
    };
    let entries = plist
        .array(key)
        .ok_or_else(|| Error::msg(format!("{} carries no {key} list", plist_path.display())))?;
    // A device slice for another architecture is remembered, so a catalog
    // that carries iOS slices only for, say, x86_64 says so plainly.
    let mut other_arch = None;
    for value in entries {
        let Some(entry) = value.as_dictionary() else {
            return Err(Error::msg(format!(
                "{} lists a slice that is not a dictionary",
                plist_path.display()
            )));
        };
        let missing = |key: &str| {
            Error::msg(format!(
                "{}: a slice carries no {key}",
                plist_path.display()
            ))
        };
        let identifier = entry
            .str("LibraryIdentifier")
            .ok_or_else(|| missing("LibraryIdentifier"))?;
        let library = entry
            .str("LibraryPath")
            .ok_or_else(|| missing("LibraryPath"))?;
        let platform = entry
            .str("SupportedPlatform")
            .ok_or_else(|| missing("SupportedPlatform"))?;
        let archs = entry
            .array("SupportedArchitectures")
            .ok_or_else(|| missing("SupportedArchitectures"))?;
        // Device iOS only. The variant key marks the slices that belong to
        // another build - the simulator, Mac Catalyst - and the identifier
        // names them too.
        if !platform.eq_ignore_ascii_case("ios")
            || entry.contains_key("SupportedPlatformVariant")
            || identifier.ends_with("-simulator")
            || identifier.ends_with("-maccatalyst")
        {
            continue;
        }
        if !archs.iter().any(|a| a.as_string() == Some(arch)) {
            other_arch = Some(identifier.to_string());
            continue;
        }
        // The library lives in the slice's own directory, named by
        // LibraryIdentifier. Both the directory and the library it promises
        // must be on disk; a catalog that says otherwise is broken.
        let slice = path.join(identifier);
        if !slice.is_dir() {
            return Err(Error::msg(format!(
                "{} promises a slice named {identifier} that it does not contain",
                path.display()
            )));
        }
        let framework = slice.join(library);
        if !framework.exists() {
            return Err(Error::msg(format!(
                "{}: slice {identifier} promises {library}, which is not there",
                framework.display()
            )));
        }
        return Ok((slice, framework));
    }
    if let Some(identifier) = other_arch {
        return Err(Error::msg(format!(
            "{} carries no iOS slice for {arch}; its device slice is {identifier}",
            path.display()
        )));
    }
    Err(Error::msg(format!(
        "{} carries no iOS device slice",
        path.display()
    )))
}

/// Build a project's target, with everything it depends on.
/// Where a build in `out` records the steps it ran.
fn steps_record(out: &Path) -> PathBuf {
    out.join("Intermediates").join("BuildCache.json")
}

/// Forget what the builds in `out` ran, so the next one runs every step.
pub fn forget_steps(out: &Path) -> Result<()> {
    match std::fs::remove_file(steps_record(out)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

/// Zip `app` as the `.ipa` at `ipa`, unless the archive there was written
/// from the bundle as it is now: a rebuild that changed nothing in the app -
/// no step ran, and signing did not touch it - keeps the archive it wrote.
pub fn write_ipa(out: &Path, app: &AppBundle, ipa: &Path) -> Result<()> {
    let mut cache = BuildCache::open(steps_record(out));
    // The archive reads the bundle's files; which files there are is part
    // of what it was written from, so one added or removed is a change.
    let files = buildcache::files(&app.dir);
    let listing: Vec<String> = files
        .iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect();
    let signature = buildcache::digest(&["ipa 1", &listing.join("\n")]);
    if cache.is_fresh(&signature, &[ipa]) {
        return Ok(());
    }
    cache.forget(ipa);
    pack::write_ipa(app, ipa)?;
    cache.record(ipa, signature, files);
    Ok(())
}

pub fn build(request: &Request) -> Result<Build> {
    let mut context = Context::new(request)?;
    let product = context.build_target(&request.target, request.configuration.as_deref())?;
    let (fresh, ran) = context.cache.borrow().counts();
    if fresh > 0 {
        tracing::info!("{fresh} of {} build steps were up to date", fresh + ran);
    }
    match product {
        Product::App(app) => Ok(Build {
            product: app.dir.clone(),
            app: Some(app),
            warnings: context.warnings,
        }),
        Product::Path(path) => Ok(Build {
            app: None,
            product: path,
            warnings: context.warnings,
        }),
        Product::Nothing => Err(Error::msg(format!(
            "{} builds no app",
            request.target.name()
        ))),
    }
}

/// What building a target produced.
enum Product {
    App(AppBundle),
    /// A library or an app extension: the file another target links or embeds.
    Path(PathBuf),
    Nothing,
}

impl Product {
    fn path(&self) -> Option<PathBuf> {
        match self {
            Product::App(app) => Some(app.dir.clone()),
            Product::Path(path) => Some(path.clone()),
            Product::Nothing => None,
        }
    }
}

/// Which bundle layout a target's product uses.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PackageType {
    App,
    Extension,
    Framework,
    /// A resource bundle: no binary, nothing an app's code links.
    Bundle,
}

/// A target's build directory, as a script's variables name it. iOS bundles are
/// flat, so the contents folder is the bundle directory itself.
struct Layout {
    contents_folder: String,
    full_product_name: String,
    executable_path: String,
    product_settings_path: String,
}

impl Layout {
    fn bundle(dir: &Path, executable: &str, plist: Option<&Path>) -> Layout {
        let name = dir
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        Layout {
            full_product_name: name.clone(),
            contents_folder: name.clone(),
            executable_path: format!("{name}/{executable}"),
            product_settings_path: plist
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
        }
    }

    /// The bundle's folders, as Xcode names them to a script: an iOS bundle
    /// is shallow, so its resources, its executable and its Info.plist are
    /// at its top, and its frameworks and plug-ins one folder in. CocoaPods'
    /// resources script copies into `UNLOCALIZED_RESOURCES_FOLDER_PATH` and
    /// copies nothing where it is not set; its frameworks script embeds into
    /// `FRAMEWORKS_FOLDER_PATH`. A target that builds no bundle has none:
    /// its executable folder is the products directory itself.
    fn folders(&self) -> Vec<(String, String)> {
        let contents = &self.contents_folder;
        if contents.is_empty() {
            return vec![("EXECUTABLE_FOLDER_PATH".to_owned(), ".".to_owned())];
        }
        let inside = |sub: &str| format!("{contents}/{sub}");
        let extension = Path::new(contents)
            .extension()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        [
            ("WRAPPER_EXTENSION", extension),
            ("EXECUTABLE_FOLDER_PATH", contents.clone()),
            ("UNLOCALIZED_RESOURCES_FOLDER_PATH", contents.clone()),
            ("WRAPPER_NAME", contents.clone()),
            ("FRAMEWORKS_FOLDER_PATH", inside("Frameworks")),
            ("SHARED_FRAMEWORKS_FOLDER_PATH", inside("SharedFrameworks")),
            ("PLUGINS_FOLDER_PATH", inside("PlugIns")),
            ("EXTENSIONS_FOLDER_PATH", inside("Extensions")),
            ("SHARED_SUPPORT_FOLDER_PATH", inside("SharedSupport")),
            ("PUBLIC_HEADERS_FOLDER_PATH", inside("Headers")),
            ("PRIVATE_HEADERS_FOLDER_PATH", inside("PrivateHeaders")),
            ("MODULES_FOLDER_PATH", inside("Modules")),
            ("INFOPLIST_PATH", inside("Info.plist")),
            ("PKGINFO_PATH", inside("PkgInfo")),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect()
    }

    /// The layout of a target that builds no bundle: a library, a tool run.
    fn outside_bundle() -> Layout {
        Layout {
            contents_folder: String::new(),
            full_product_name: String::new(),
            executable_path: String::new(),
            product_settings_path: String::new(),
        }
    }
}

/// Targets already built: project file and target id, to the product path.
type Built = BTreeMap<(PathBuf, String), Option<PathBuf>>;

/// Which project file and target id produce a product file name, so a build can
/// find the target behind a library it links.
type Producers = BTreeMap<String, (PathBuf, String)>;

/// One build: the toolchain and SDK, the directories, and what is already built.
struct Context<'a> {
    tools: &'a Tools,
    sdk: &'a SdkPaths,
    /// The project the requested target belongs to.
    root: &'a Project,
    /// The configuration the request named. Xcode's Release builds set
    /// `DEAD_CODE_STRIPPING=YES`, and the link's dead-strip follows it.
    configuration: Option<String>,
    /// Nested `.xcodeproj` files the build has opened, keyed by path.
    projects: BTreeMap<PathBuf, Rc<Project>>,
    /// Every target's product file name, so a linked file finds its producer.
    producers: Producers,
    /// The app icons actool compiled from a target's asset catalogs, which
    /// key its bundle's `CFBundleIcons`, by the target's work directory: a
    /// target built in the middle of another keeps its own.
    asset_keys: BTreeMap<PathBuf, Dictionary>,
    /// The keys the interface compiles left for a bundle, from each tool's
    /// partial Info.plist, by the target's work directory. An iOS
    /// interface adds none; a tool that names bundle keys has them merged
    /// before the plist is completed.
    interface_keys: BTreeMap<PathBuf, Dictionary>,
    /// The program the build spawns its tools as - the xtool
    /// binary. A library user with no program runs the same tool code in
    /// process.
    tool_program: Option<PathBuf>,
    /// The AIR modules this target's Metal sources compiled: metallib's
    /// inputs, and the bundle's metallib's contents.
    air: Vec<PathBuf>,
    /// `BUILT_PRODUCTS_DIR`: every target's product lands here, the way Xcode's
    /// `Release-iphoneos` directory holds the whole build's.
    products: PathBuf,
    /// Intermediates: objects, module caches, generated scripts and shims.
    work: PathBuf,
    /// The `PATH` prefix an `xcrun` shim and a target-aware `clang` live in.
    bin: PathBuf,
    /// `DEVELOPER_DIR`: the bundle's `Developer` directory.
    developer: PathBuf,
    triple: String,
    arch: String,
    sdk_version: String,
    /// Swift package checkouts and builds: the root SwiftPM's `--scratch-path`
    /// writes under, kept out of the project the way Xcode keeps it out.
    packages: PathBuf,
    /// `Package.resolved`: the commit each package identity is pinned to.
    pins: BTreeMap<String, String>,
    /// The workspace's pins with the state each carries, by identity, read
    /// the first time a package's own resolution is unified with them.
    pin_states: BTreeMap<String, serde_json::Value>,
    pins_loaded: bool,
    /// The directories a workspace lists as members that are Swift packages:
    /// their manifests own the products no reference of the project names -
    /// one app's LibCoreFfi is a product of the workspace's
    /// BinaryDependencies package.
    workspace_packages: Vec<PathBuf>,
    /// The roots of the packages built by a name no reference owns, keyed by
    /// the synthetic id the build records them under.
    workspace_roots: BTreeMap<String, PathBuf>,
    /// Each package root's `swift package describe --type json`, read once:
    /// the graph's walks ask one manifest for products, dependencies and
    /// names, and a manifest's load is a spawn.
    describes: BTreeMap<PathBuf, serde_json::Value>,
    /// Packages this build has built: package id, its products and where.
    package_builds: BTreeMap<String, PackageBuild>,
    /// The package flags the current target's compiles and links read.
    pkgs: PackageFlags,
    warnings: Vec<String>,
    built: Built,
    scripts: usize,
    /// The `/usr` overlay scripts see macOS's tool paths through, made the
    /// first time a script runs; `None` inside on a host that cannot.
    mac_paths: Option<Option<crate::macpaths::MacPaths>>,
    /// Each package reference's root, once it is checked out at its pin.
    package_roots: BTreeMap<String, PathBuf>,
    /// What each step of the last build in this directory ran and read:
    /// a step whose command and inputs are as they were, and whose outputs
    /// are there, is not run again, as Xcode's incremental build skips it.
    cache: RefCell<BuildCache>,
}

impl<'a> Context<'a> {
    fn new(request: &'a Request) -> Result<Context<'a>> {
        let configuration = request.configuration.as_deref();
        let name = configuration.unwrap_or("Release").to_ascii_lowercase();
        // The build runs its children in their own directories - `swift
        // build` in the package's root, a script phase in the project's
        // source root - and a path relative to this process's cwd
        // answers a different file there. The whole out directory is
        // spelled absolute once, the way Xcode's DerivedData is, and
        // every directory the build hands a child keeps its meaning.
        let out = std::path::absolute(request.out_dir)
            .map_err(|e| Error::msg(format!("cannot name {}: {e}", request.out_dir.display())))?;
        let products = out.join(format!("{name}-iphoneos"));
        let work = out.join("Intermediates");
        std::fs::create_dir_all(&products)?;
        std::fs::create_dir_all(&work)?;
        let developer = crate::developer::for_bundle(&request.sdk.bundle)?;
        let settings = request.target.settings_with(
            configuration,
            Some(&request.sdk.sdk),
            Some(&products),
            Some(&developer),
        )?;
        // Xcode names the configuration's products directory
        // `$(CONFIGURATION)$(EFFECTIVE_PLATFORM_NAME)` — "Release-iphoneos" —
        // and CocoaPods' paths are written against that name. The build lays
        // the directory out under the requested configuration, lowercased; an
        // alias answers each spelling: the request's own, and the one the
        // target resolves to. One large app has no configuration named `Release`,
        // so a build asking for it runs `App Store Release`, and its pods
        // write their products under a directory of that name.
        for spelling in [configuration.unwrap_or("Release"), settings.configuration()] {
            let alias = format!("{}-iphoneos", spelling);
            if alias == name {
                continue;
            }
            let alias = out.join(&alias);
            if std::fs::symlink_metadata(&alias).is_err() {
                std::os::unix::fs::symlink(&products, &alias)?;
            }
        }
        let arch = request
            .arch
            .clone()
            .or_else(|| settings.archs().first().cloned())
            .unwrap_or_else(|| "arm64".to_owned());
        let triple = triple(&arch, &settings.deployment_target());
        // `iPhoneOS27.1.sdk` ends in the SDK version scripts ask `xcrun` for.
        let stem = request
            .sdk
            .sdk
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .trim_end_matches(".sdk")
            .to_owned();
        let sdk_version: String = stem.chars().skip_while(|c| !c.is_ascii_digit()).collect();

        let mut context = Context {
            tools: request.tools,
            sdk: request.sdk,
            root: request.target.project(),
            projects: BTreeMap::new(),
            producers: Producers::new(),
            asset_keys: BTreeMap::new(),
            interface_keys: BTreeMap::new(),
            tool_program: request.tool_program.clone(),
            air: Vec::new(),
            products,
            work,
            bin: out.join("bin"),
            developer,
            triple,
            arch,
            sdk_version,
            packages: out.join("SourcePackages"),
            pins: load_pins(request.target.project()),
            pin_states: BTreeMap::new(),
            pins_loaded: false,
            workspace_packages: Vec::new(),
            workspace_roots: BTreeMap::new(),
            describes: BTreeMap::new(),
            package_builds: BTreeMap::new(),
            pkgs: PackageFlags::default(),
            warnings: Vec::new(),
            built: Built::new(),
            scripts: 0,
            mac_paths: None,
            package_roots: BTreeMap::new(),
            cache: RefCell::new(BuildCache::open(steps_record(&out))),
            configuration: request.configuration.clone(),
        };
        context.register(request.target.project());
        // A build runs inside a workspace, and Xcode resolves implicit
        // dependencies across its members. One app's Pods project is a member
        // of App.xcworkspace, reached by no edge of App.xcodeproj, and
        // ServiceKit's links name the products its targets produce -
        // MediaRTC among them. The workspace beside the project opens
        // with the build: every project the manifest lists registers its
        // producers, and every package directory it lists answers a product
        // no reference of the project names.
        if let Some(workspace) = workspace_dir(request.target.project()) {
            for member in pbxproj::workspace_members(&workspace) {
                if member.extension().is_some_and(|ext| ext == "xcodeproj") {
                    tracing::debug!("workspace: opening project {}", member.display());
                    if let Err(e) = context.opened(&member) {
                        context.warn(format!("cannot open {}: {e}", member.display()));
                    }
                } else if member.join("Package.swift").is_file() {
                    tracing::debug!("workspace: opening package {}", member.display());
                    context.workspace_packages.push(member);
                }
            }
            // Xcode attaches the package whose manifest sits beside the
            // workspace itself: it is no member of the member list, and the
            // products its graph owns answer the names the targets declare.
            // One app declares `XcodeTarget_App` under no reference,
            // and the manifest the workspace opens with is `Package.swift`
            // next to `App.xcworkspace`.
            if let Some(dir) = workspace.parent() {
                let manifest = dir.join("Package.swift");
                if manifest.is_file() && !context.workspace_packages.iter().any(|p| p == dir) {
                    tracing::debug!("workspace: opening root package {}", dir.display());
                    context.workspace_packages.push(dir.to_path_buf());
                }
            }
        }
        // Xcode resolves implicit dependencies workspace-wide: an app's
        // project dependency names the nested project, and every target of
        // that project becomes a producer a link can point at. CocoaPods' Pods
        // project is reached only through the app's dependency edge, and
        // one app's ServiceKit — which links `MediaRTC.framework`
        // from the products directory with no edge of its own — compiles
        // before any step opens the Pods project. Opening every nested project
        // the root's targets name registers their producers up front, so the
        // implicit dependency is visible to the first compile.
        let mut nested: Vec<PathBuf> = Vec::new();
        for target in context.root.targets() {
            for dependency in target.dependencies() {
                if let Dependency::Project { project, .. } = dependency {
                    nested.push(project);
                }
            }
        }
        for project in nested {
            if let Err(e) = context.opened(&project) {
                context.warn(format!("cannot open {}: {e}", project.display()));
            }
        }
        context.write_shims()?;
        Ok(context)
    }

    /// Every product name one target of `project` builds. Xcode's implicit
    /// dependencies come from these: a framework phase that names a file the
    /// build produces gets that target built first, dependency edge or not.
    fn register(&mut self, project: &Project) {
        for target in project.targets() {
            if let Some(file) = target.product_file_name() {
                self.producers
                    .entry(file)
                    .or_insert_with(|| (project.path().to_path_buf(), target.id().to_owned()));
            }
        }
    }

    /// A nested project, opened once and registered once.
    fn opened(&mut self, path: &Path) -> Result<Rc<Project>> {
        if let Some(known) = self.projects.get(path) {
            return Ok(known.clone());
        }
        let opened = Rc::new(Project::open(path)?);
        self.register(&opened);
        // Two keys name one project: the path its caller used, and the file
        // `Project::open` resolved it to - the key a producer names a project
        // by, which is how an implicit dependency finds the target to build.
        self.projects.insert(path.to_path_buf(), opened.clone());
        if opened.path() != path {
            self.projects
                .insert(opened.path().to_path_buf(), opened.clone());
        }
        Ok(opened)
    }

    /// Every header of `project`, linked into one directory under the name a
    /// bare `#include` asks for.
    ///
    /// A source includes a header of its own project by its name alone:
    /// libarchive's sources include `config.h`, which sits outside every search
    /// path the target that compiles them declares. Xcode answers the name from
    /// a headermap of the project's files. A directory of links searched with
    /// `-I` answers it the same way, and clang reads it as any other path.
    ///
    /// A name the SDK answers for its own is left to the SDK. A project header
    /// carrying a system header's name is not a C header the compiler should
    /// see - one app's `math.h` is a file of assembly macros - and a `-I` directory
    /// that shadows one breaks the SDK's own headers and the modules built
    /// from them.
    fn expose_headers(
        &self,
        project: &Project,
        work: &Path,
        configuration: Option<&str>,
    ) -> Result<()> {
        let dir = work.join("ProjectHeaders");
        std::fs::create_dir_all(&dir)?;
        let system = self.sdk.sdk.join("usr/include");
        for header in project.headers() {
            let name = header.file_name().unwrap_or_default();
            if system.join(name).exists() {
                continue;
            }
            let link = dir.join(name);
            // The name is taken: one file answers it, the way a headermap's
            // single entry does.
            if std::fs::symlink_metadata(&link).is_ok() {
                continue;
            }
            std::os::unix::fs::symlink(&header, &link).map_err(|e| {
                Error::msg(format!(
                    "cannot answer `{}` with {}: {e}",
                    link.file_name().unwrap_or_default().to_string_lossy(),
                    header.display()
                ))
            })?;
        }
        // A SwiftPM package's headers answer the same bare includes the
        // project's do: Xcode's headermap spans the workspace, so the app's
        // VLCSlider.h reads `#import "OBSlider.h"` from the package. Each
        // module map names its umbrella header, and the directory beside it
        // carries the module's headers - a name the project's own headers
        // took stays the project's.
        for map in &self.pkgs.module_maps {
            let Some(umbrella) = umbrella_dir(map) else {
                continue;
            };
            let mut headers = Vec::new();
            headers_under(&umbrella, &mut headers);
            for header in headers {
                let name = header.file_name().unwrap_or_default();
                if system.join(name).exists() {
                    continue;
                }
                let link = dir.join(name);
                if std::fs::symlink_metadata(&link).is_ok() {
                    continue;
                }
                // Two packages answering one name is the tree's own, and the
                // first answer stands: no build reads the second.
                let _ = std::os::unix::fs::symlink(&header, &link);
            }
        }
        // A framework's module-style include — ServiceKit's prefix
        // header writes `#import <ServiceKit/Asserts.h>` — answers
        // from the framework's own bundle, whose module map makes the header
        // part of a *named* clang module. A directory of links beside the
        // project's headers answers it first, clang reading `-I` before `-F`,
        // and a header taken that way is imported into the importer's
        // main-file module: Swift records every reference it makes under that
        // name, and no reader of the built module can find it — a consumer of
        // ServiceKit refuses to deserialize the declaration. The bundle
        // publishes its headers as links to the very source files this
        // directory links, so clang merges a module-style include with a bare
        // one by inode and defines an `NS_INLINE` function once.
        for target in project.targets() {
            if target.kind() != TargetKind::Framework {
                continue;
            }
            let Ok(settings) = target.settings_with(
                configuration,
                Some(self.sdk.sdk.as_path()),
                Some(self.products.as_path()),
                Some(self.developer.as_path()),
            ) else {
                continue;
            };
            // A build before this one laid the directory down; take its
            // links away. The framework's generated Swift header, which its
            // own sources include by the module's name, lives there too and
            // stays: removed, it is written again, and every source that
            // includes it compiles again.
            let module = dir.join(module_name(&settings.product_name()));
            for entry in std::fs::read_dir(&module).into_iter().flatten().flatten() {
                if entry.file_type().is_ok_and(|kind| kind.is_symlink()) {
                    std::fs::remove_file(entry.path())?;
                }
            }
            let _ = std::fs::remove_dir(&module);
        }
        Ok(())
    }

    /// Build one target by project path and id. A nested project is taken out
    /// of the registry for the duration, so the target built here does not
    /// borrow the build it runs on.
    /// Run one of the build's tools at its own name: `xtool actool ...`,
    /// `xtool metal ...`. A step is a spawn of the tool Xcode spawns, so no
    /// step carries a handler of its own, and the wall a tool carries -
    /// metal compiles no Metal source on this host - reaches the build as
    /// the tool's own answer. A library user with no program runs the same
    /// tool code in process.
    /// Run one of xtool's tools, unless the run that wrote `outputs` - the
    /// first names it - read what `inputs` are now, under the same
    /// arguments and the same program.
    fn spawn_tool_cached(
        &self,
        name: &str,
        args: &[String],
        inputs: Vec<PathBuf>,
        outputs: &[&Path],
    ) -> Result<()> {
        let program = self
            .tool_program
            .clone()
            .or_else(|| std::env::current_exe().ok())
            .unwrap_or_default();
        let mut cmd = Command::new(&program);
        cmd.arg(name).args(args);
        let signature = buildcache::signature(&cmd, &[]);
        if self.cache.borrow_mut().is_fresh(&signature, outputs) {
            return Ok(());
        }
        if let Some(first) = outputs.first() {
            self.cache.borrow_mut().forget(first);
        }
        self.spawn_tool(name, args)?;
        if let Some(first) = outputs.first() {
            self.cache.borrow_mut().record(first, signature, inputs);
        }
        Ok(())
    }

    fn spawn_tool(&self, name: &str, args: &[String]) -> Result<()> {
        match &self.tool_program {
            Some(program) => {
                let mut cmd = Command::new(program);
                cmd.arg(name).args(args);
                run(&mut cmd, name)
            }
            None => resourcetools::run(name, args),
        }
    }

    fn build_target_in(
        &mut self,
        path: &Path,
        id: &str,
        configuration: Option<&str>,
    ) -> Result<()> {
        if path == self.root.path() {
            if let Some(target) = self.root.target_by_id(id) {
                self.build_target(&target, configuration)?;
            }
            return Ok(());
        }
        let Some(owned) = self.projects.remove(path) else {
            return Ok(());
        };
        let result = match owned.target_by_id(id) {
            Some(target) => self.build_target(&target, configuration).map(|_| ()),
            None => Ok(()),
        };
        self.projects.insert(path.to_path_buf(), owned);
        result
    }

    /// Build the targets behind the libraries a link reads from the build's own
    /// products directory, which is how an app links a library its project
    /// never declared a dependency on.
    fn build_implicit(&mut self, links: &[Link], configuration: &str) -> Result<()> {
        let mut wanted = Vec::new();
        for link in links {
            match link {
                Link::StaticLibrary(path) | Link::Dylib(path) => {
                    if path.parent() != Some(self.products.as_path()) {
                        continue;
                    }
                    let Some(name) = path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                    else {
                        continue;
                    };
                    if let Some(owner) = self.producers.get(&name) {
                        if !self.built.contains_key(owner) {
                            wanted.push(owner.clone());
                        }
                    }
                }
                // A framework the build produces answers the app's
                // `-framework Name` from the products directory, so its
                // target is built first: Xcode's implicit dependency.
                Link::Framework { name, .. } => {
                    let file = format!("{name}.framework");
                    match self.producers.get(&file) {
                        Some(owner) => {
                            tracing::debug!(
                                "implicit: {file}: producer {} {}",
                                owner.0.display(),
                                owner.1
                            );
                            if !self.built.contains_key(owner) {
                                wanted.push(owner.clone());
                            }
                        }
                        None => tracing::debug!("implicit: {file}: no producer"),
                    }
                }
                _ => {}
            }
        }
        for (path, id) in wanted {
            self.build_target_in(&path, &id, Some(configuration))?;
        }
        Ok(())
    }

    /// Report a warning as it happens. A build that stops on an error has no
    /// end to report them at, and the reason it stopped is usually one of them.
    fn warn(&mut self, message: String) {
        println!("warning: {message}");
        self.warnings.push(message);
    }

    /// Everything one compile, link or archive step of `target` reads.
    fn job<'c>(&'c self, target: &'c Target, settings: &'c Settings, work: &'c Path) -> Job<'c> {
        let arch = self.arch.clone();
        let deployment = settings.deployment_target();
        Job {
            tools: self.tools,
            settings,
            target,
            sdk: self.sdk,
            configuration: self.configuration.clone(),
            triple: triple(&arch, &deployment),
            arch,
            work,
            kind: target.kind(),
            pkgs: &self.pkgs,
            products: &self.products,
            dep_framework_paths: self.dep_framework_paths(target, settings),
            cache: &self.cache,
        }
    }

    /// The project targets a target's frameworks phase links, keyed by the
    /// project's path and the target's id, so a producer's settings can be
    /// read the way the consumer's are.
    fn linked_products(&self, target: &Target, settings: &Settings) -> Vec<(PathBuf, String)> {
        // The manifest's declared dependencies first: one app's ShareExtension
        // links no project framework in its frameworks phase — its modules
        // come from Swift's autolink, and the phase carries only packages —
        // so the walk seeds from the dependencies naming ServiceKit
        // and AppUI.
        let mut out: Vec<(PathBuf, String)> = target
            .dependencies()
            .into_iter()
            .filter_map(|dependency| match dependency {
                Dependency::Target(id) => Some((target.project().path().to_path_buf(), id)),
                _ => None,
            })
            .collect();
        out.extend(target.links(settings).iter().filter_map(|link| match link {
            Link::Framework { name, .. } => {
                self.producers.get(&format!("{name}.framework")).cloned()
            }
            _ => None,
        }));
        out
    }

    /// The framework search paths of the frameworks a target links, and of
    /// the frameworks those link, transitively. A consumer of a framework's
    /// module reads the modules that module reads itself: one app's
    /// ShareExtension imports ServiceKit, whose module publicly
    /// imports MediaRTC, and the extension's own settings inherit no
    /// path to that framework's bundle — no Pods xcconfig names one, and
    /// the project's settings name none. Xcode's single-graph build hands a
    /// consumer the directories its producers were built to read; copy them
    /// from each producer's own settings here.
    fn dep_framework_paths(&self, target: &Target, settings: &Settings) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut seen = BTreeSet::new();
        let configuration = Some(settings.configuration());
        let mut queue = self.linked_products(target, settings);
        while let Some(key) = queue.pop() {
            if !seen.insert(key.clone()) {
                continue;
            }
            let project: &Project = if key.0 == *self.root.path() {
                self.root
            } else {
                match self.projects.get(&key.0) {
                    Some(project) => project,
                    None => continue,
                }
            };
            let Some(producer) = project.target_by_id(&key.1) else {
                continue;
            };
            let Ok(producer) = producer.settings_with(
                configuration,
                Some(&self.sdk.sdk),
                Some(&self.products),
                Some(&self.developer),
            ) else {
                continue;
            };
            // A producer's relative entry answers from its own SRCROOT.
            out.extend(producer.framework_search_paths().into_iter().map(|word| {
                let path = Path::new(&word);
                if path.is_absolute() {
                    path.to_path_buf()
                } else {
                    pbxproj::normalize(&producer.src_root().join(path))
                }
            }));
        }
        out
    }

    /// Build a target and everything it depends on, once. A target already
    /// built answers with what it produced, which is how a dependency shared
    /// by two targets is built by the first and reused by the second.
    fn build_target(&mut self, target: &Target, configuration: Option<&str>) -> Result<Product> {
        let key = (
            target.project().path().to_path_buf(),
            target.id().to_owned(),
        );
        if let Some(done) = self.built.get(&key) {
            return Ok(match done {
                Some(path) => Product::Path(path.clone()),
                None => Product::Nothing,
            });
        }
        // Marked before recursing: a dependency cycle ends here rather than
        // walking itself forever.
        self.built.insert(key.clone(), None);

        let settings = target.settings_with(
            configuration,
            Some(&self.sdk.sdk),
            Some(&self.products),
            Some(&self.developer),
        )?;
        let kind = target.kind();
        if kind == TargetKind::Tests {
            self.warn(format!("{} is a test target: not built", target.name()));
            return Ok(Product::Nothing);
        }
        // SDKROOT is a name, and a versioned one counts: iphoneos18.2 is a
        // device SDK as much as plain iphoneos is.
        let sdk = settings.sdk_setting();
        if !sdk.starts_with("iphoneos") {
            self.warn(format!(
                "{} builds for {sdk}; only iphoneos is built here",
                target.name()
            ));
            return Ok(Product::Nothing);
        }
        let work = self.work.join(module_name(target.name()));
        std::fs::create_dir_all(&work)?;
        // A source includes a header of its own project by its name alone, and
        // the dependencies build with the same answers in reach, so the names
        // are linked before anything compiles.
        self.expose_headers(target.project(), &work, configuration)?;
        for dependency in target.dependencies() {
            self.build_dependency(target, &dependency, configuration, &work)?;
        }

        let archs = settings.archs();
        if archs.len() > 1 {
            self.warn(format!(
                "{} names {} architectures; building {} alone, the way a device build ships",
                target.name(),
                archs.join(", "),
                archs[0]
            ));
        }

        // The packages a target imports are built, and their flags are what
        // this target's compiles and links read. A dependency built above ran
        // with the outer target's flags, and restores them when it returns.
        let pkgs = self.package_flags(target, &settings, configuration)?;
        let outer = std::mem::replace(&mut self.pkgs, pkgs);
        // A package's headers answer the project's bare includes too, and its
        // module maps are known only now that the packages are built: the
        // links above ran without them, and this fills in what they carry.
        self.expose_headers(target.project(), &work, configuration)?;
        let product = match kind {
            TargetKind::App => self.bundle(target, &settings, &work, PackageType::App),
            TargetKind::AppExtension => {
                self.bundle(target, &settings, &work, PackageType::Extension)
            }
            TargetKind::Framework => self.bundle(target, &settings, &work, PackageType::Framework),
            TargetKind::Bundle => self.bundle(target, &settings, &work, PackageType::Bundle),
            TargetKind::StaticLibrary => self.library(target, &settings, &work),
            TargetKind::Legacy => self.run_tool(target, &settings, &work),
            TargetKind::Aggregate => self.run_scripts(target, &settings, &work),
            TargetKind::CommandTool | TargetKind::Other | TargetKind::Tests => {
                self.warn(format!(
                    "{} builds a product this build does not produce",
                    target.name()
                ));
                Ok(Product::Nothing)
            }
        }?;
        self.pkgs = outer;
        self.built.insert(key, product.path());
        Ok(product)
    }

    /// Build one dependency: a target of the same project, or a target of a
    /// nested `.xcodeproj` opened from disk. `work` is the owner's directory,
    /// where the dependency's sources are read from as well.
    fn build_dependency(
        &mut self,
        owner: &Target,
        dependency: &Dependency,
        configuration: Option<&str>,
        work: &Path,
    ) -> Result<()> {
        match dependency {
            Dependency::Target(id) => {
                if let Some(target) = owner.project().target_by_id(id) {
                    self.build_target(&target, configuration)?;
                }
                Ok(())
            }
            Dependency::Project { project, target } => {
                let sub = self.opened(project)?;
                // A target of a nested project reads that project's headers by
                // name: libarchive's sources include `config.h`, and the app
                // target compiles them as its own.
                self.expose_headers(&sub, work, configuration)?;
                match sub.target(target) {
                    Some(sub_target) => {
                        self.build_target(&sub_target, configuration)?;
                        Ok(())
                    }
                    // A nested project's target the build cannot find is
                    // a dependency that builds nothing: the build stops.
                    None => Err(Error::msg(format!(
                        "{} has no target {target}",
                        project.file_name().unwrap_or_default().to_string_lossy()
                    ))),
                }
            }
        }
    }

    /// The flags one target reads for its Swift packages, building every
    /// package it imports first. A package that fails to build stops the
    /// build, naming the package and the compiler's own reason.
    fn package_flags(
        &mut self,
        target: &Target,
        settings: &Settings,
        configuration: Option<&str>,
    ) -> Result<PackageFlags> {
        let mut flags = PackageFlags::default();
        // The targets whose objects this link has taken, so a module built
        // into two scratches enters this link's line once.
        let mut built: BTreeSet<String> = BTreeSet::new();
        let products = target.product_dependencies();
        let configuration = match configuration {
            Some(name) if name.eq_ignore_ascii_case("debug") => toolchain::Configuration::Debug,
            _ => toolchain::Configuration::Release,
        };
        // Every imported product, grouped by the package it comes from: a
        // package is built once, with the union of the products wanted.
        let mut wanted: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        // A frameworks entry can name a product and carry no `package` field:
        // one app's `LibCoreFfi` takes its name from the `libcore` package,
        // whose manifest declares the product as `LibCoreFFI`. Xcode matches
        // the product to the package by name; the build does the same, through
        // the manifest, which is the one place that says both the package and
        // the product's real spelling.
        let mut unowned: BTreeSet<String> = BTreeSet::new();
        for product in products {
            let Some(package) = product.package() else {
                unowned.insert(product.product_name().to_owned());
                continue;
            };
            wanted
                .entry(package.id().to_owned())
                .or_default()
                .insert(product.product_name().to_owned());
        }
        // The frameworks phase's package entries name what the link reads.
        let mut linked: BTreeSet<String> = BTreeSet::new();
        for link in target.links(settings) {
            if let Link::Package { name } = link {
                linked.insert(name);
            }
        }
        // Xcode compiles every target with the workspace's whole package
        // graph visible: one app's networking file imports OpenSSL, and the
        // extension targets that compile it declare only the other packages.
        // Build every product any target declares, hand this compile the
        // graph's module paths, and link the graph's objects, the way a macOS
        // build answers the import.
        let mut graph: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for target in self.root.targets() {
            for product in target.product_dependencies() {
                if let Some(package) = product.package() {
                    graph
                        .entry(package.id().to_owned())
                        .or_default()
                        .insert(product.product_name().to_owned());
                }
            }
        }
        // The workspace's packages join the graph the way its references do:
        // Xcode hands every target the workspace's whole package graph.
        // One app's BinaryDependencies is such a member, and every link that
        // carries libcore's objects reads the C archive its binary target
        // downloads - the graph's slice scan below feeds it, spelled as the
        // manifest spells the products. The graph's walk reaches beyond the
        // members through the local packages each manifest declares:
        // one app's `Modules` is a member of no list, and the app's names
        // answer it only from there.
        for root in self.package_graph() {
            let products = self.describe_products(&root);
            if products.is_empty() {
                continue;
            }
            let id = self.graph_root_id(&root);
            graph.entry(id).or_default().extend(products);
        }
        // The unowned products join the graph under the package whose identity
        // their name begins with, spelled the way the manifest spells them:
        // `swift build --product` answers only the real name. The pairs keep
        // the import's spelling, which the module below is aliased to.
        let mut aliased: Vec<(String, String, String)> = Vec::new();
        for name in &unowned {
            // The package a frameworks entry means when it carries no
            // `package` field. One app's LibCoreFfi is a product of the
            // libcore package family, whose identity the name begins
            // with, yet the manifest of that checkout declares no such
            // product - the product lives in the manifest of the package
            // Xcode resolves the name in. The manifests answer the name:
            // the packages whose identity it begins with are asked first,
            // the way Xcode reads an unowned name, then every reference.
            let lower = name.to_lowercase();
            let mut ids: Vec<String> = Vec::new();
            for package in self.root.package_references() {
                let id = package.id().to_owned();
                let fits = package
                    .identity()
                    .is_some_and(|identity| lower.starts_with(&identity.to_lowercase()));
                if fits {
                    ids.insert(0, id);
                } else {
                    ids.push(id);
                }
            }
            let mut owner = None;
            for id in &ids {
                if let Some(real) = self
                    .manifest_products(id)
                    .into_iter()
                    .find(|product| product.eq_ignore_ascii_case(name))
                {
                    owner = Some((id.clone(), real));
                    break;
                }
            }
            // A package the graph owns - a workspace member, the package
            // beside the workspace, a local package reached from them -
            // owns products no project reference declares: one app
            // imports LibCoreFfi, a product of the BinaryDependencies
            // package, and that package is a workspace member, not a
            // package reference of the project. One app names
            // `XcodeTarget_ShareExtension` with no reference and no member:
            // the product is `Modules`', reached through the repo-root
            // package's `.package(path: "Modules")`. The graph's manifests
            // are asked the way the references are.
            if owner.is_none() {
                for root in self.package_graph() {
                    let Some(real) = self
                        .describe_products(&root)
                        .into_iter()
                        .find(|product| product.eq_ignore_ascii_case(name))
                    else {
                        continue;
                    };
                    owner = Some((self.graph_root_id(&root), real));
                    break;
                }
            }
            // A package product that resolves to no package is a link
            // the build cannot perform: the dependency's code enters the
            // app in no shape, so the build stops naming it.
            let (package, real) = match owner {
                Some(pair) => pair,
                None => return Err(Error::msg(format!("product {name} names no package"))),
            };
            graph
                .entry(package.clone())
                .or_default()
                .insert(real.clone());
            // A frameworks entry is a declaration: Xcode links the product's
            // code into the target, the way an owned entry's code is linked.
            // blurhash joins SSK's frameworks phase with no `package` field,
            // so it arrived as unowned and reached no link - and SSK's Swift
            // reads its UIImage extension. The declared loop below archives
            // it.
            wanted
                .entry(package.clone())
                .or_default()
                .insert(real.clone());
            if real != *name {
                aliased.push((package, name.clone(), real));
            }
        }
        // A frameworks entry names a product the link reads, owner found or
        // not: Xcode links its code into the target the way an owned entry
        // does. blurhash joins SSK's link as the UIImage extension its Swift
        // reads, and the declared loop below archives it.
        // A declared product is asked the way Xcode asks it: the name is
        // looked up in the reference's own manifest first, then in the
        // local packages that manifest reaches. One app declares
        // `XcodeTarget_App` under the repo-root package, whose manifest
        // declares no products at all, and the product is `Modules`',
        // reached through the root's `.package(path: "Modules")`. The
        // build builds it from the package that declares it, spelling the
        // product the way that manifest spells it.
        let mut wanted_by_owner: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (id, names) in std::mem::take(&mut wanted) {
            for name in names {
                let (owner, real) = self.product_owner(&id, &name).unwrap_or((id.clone(), name));
                wanted_by_owner.entry(owner).or_default().insert(real);
            }
        }
        let mut declared: BTreeSet<String> = BTreeSet::new();
        for (id, names) in wanted_by_owner {
            // A declared package is a dependency of this target's link.
            // Its build's failure is the build's failure, named by the
            // package and the reason - not a `no such module` in a
            // compile two targets from here.
            let dir = self
                .build_package(&id, &names, configuration)
                .map_err(|e| Error::msg(format!("package {id}: {e}")))?;
            declared.insert(id.clone());
            // The swift-build backend writes `.swiftmodule` files into the
            // product directory itself, and one module map per C target,
            // named for it, under the build's intermediates.
            flags.modules.push(dir.clone());
            let modules = dir.join("Modules");
            if modules.is_dir() {
                flags.modules.push(modules);
            }
            let includes = dir.join("include");
            if includes.is_dir() {
                flags.includes.push(includes);
            }
            if let Some(done) = self.package_builds.get(&id) {
                let generated = module_maps(&done.scratch);
                // Sources include a C target's umbrella as `Name/Header.h` -
                // one pod's `Kit.h` includes `<KitCore/KitCore.h>` -
                // and an angle include answers only from a search path: every
                // module map's umbrella directory joins the importer's, the
                // way Xcode's SwiftPM integration hands a package's public
                // headers to the targets that read it.
                for map in generated.iter().chain(done.maps.iter()) {
                    flags.includes.extend(public_header_dirs(map));
                }
                flags.module_maps.extend(generated);
                // A package's sources carry their own module maps: the Store
                // target's module answers `import Store` through the map
                // beside its headers, the way SwiftPM hands that target's
                // module to an importer. The map's directory answers the
                // `Name/...` includes its headers make.
                for map in &done.maps {
                    // A checkout's own map names a module and headers the
                    // checkout carries. A template beside a binary
                    // xcframework - MediaKit's - declares an umbrella the
                    // checkout does not carry: its directory joins no
                    // search path, its map enters no compile, and the
                    // framework bundle's own map answers that module from
                    // `-F`. A map that declares no umbrella at all -
                    // DBSQLite's `header "shim.h"` - builds its module
                    // from the headers beside the map, and the app target
                    // that imports it reads the module from there.
                    if declares_missing_umbrella(map) {
                        continue;
                    }
                    if let Some(dir) = map.parent() {
                        flags.includes.push(dir.to_path_buf());
                    }
                    flags.module_maps.push(map.clone());
                }
            }
            // A product arrives with the products it needs: the target names
            // StoreSwift, whose module imports the Store framework, and the
            // build wrote both. Xcode links and embeds a product's whole
            // closure, so read every product the build left, named or not.
            let names = names
                .intersection(&linked)
                .cloned()
                .chain(
                    [dir.clone(), dir.join("PackageFrameworks")]
                        .into_iter()
                        .flat_map(|d| std::fs::read_dir(d).into_iter().flatten().flatten())
                        .filter_map(|entry| {
                            let name = entry.path().file_name()?.to_string_lossy().into_owned();
                            let rest = name.strip_prefix("lib")?;
                            [".so", ".dylib", ".a", ".framework"]
                                .into_iter()
                                .find_map(|ext| rest.strip_suffix(ext))
                                .map(|product| product.to_owned())
                        }),
                )
                .collect::<BTreeSet<String>>();
            for name in &names {
                let stem = dir.join(format!("lib{name}"));
                let archive = stem.with_extension("a");
                let dylib = stem.with_extension("dylib");
                let so = stem.with_extension("so");
                let framework = dir
                    .join(format!("{name}.framework"))
                    .is_dir()
                    .then(|| dir.join(format!("{name}.framework")))
                    .or_else(|| {
                        // The swift-build backend writes frameworks into the
                        // `PackageFrameworks` directory below the products,
                        // not among them.
                        let nested = dir
                            .join("PackageFrameworks")
                            .join(format!("{name}.framework"));
                        nested.is_dir().then_some(nested)
                    });
                if archive.is_file() {
                    // The archive is the product's objects, archived. The
                    // link reads the same code loose below - merge_objects
                    // collects every object the build wrote, the product's
                    // own targets included - and this ld64.lld port reads
                    // archives eagerly: a member that defines a symbol the
                    // loose code defines is a duplicate. The loose objects
                    // are the product's closure; the archive answers no
                    // reference they leave open, so it stands down.
                } else if dylib.is_file() {
                    flags.lib_dirs.push(dir.clone());
                    flags.libs.push(name.clone());
                    flags.dylibs.push(dylib);
                } else if so.is_file() {
                    // The stack names Mach-O dylibs `lib<name>.so`, the naming
                    // the Android toolchain has always used.
                    flags.lib_dirs.push(dir.clone());
                    flags.libs.push(name.clone());
                    flags.dylibs.push(so);
                } else if let Some(framework) = framework {
                    // A binary target arrives as a framework bundle: the driver
                    // links it by name from the directory that holds it, and
                    // the bundle carries the whole directory.
                    flags
                        .framework_dirs
                        .push(framework.parent().unwrap_or(dir.as_path()).to_path_buf());
                    self.alias_framework(&framework);
                    flags.frameworks.push(framework);
                } else {
                    // A binary target's code is the artifact's archive, which
                    // the graph's slice scan feeds to the link: the product
                    // is the artifact, and no file beside the build names it.
                    let artifact = self.package_builds.get(&id).is_some_and(|done| {
                        let mut catalogs = Vec::new();
                        find_xcframeworks(&done.scratch.join("artifacts"), name, &mut catalogs);
                        !catalogs.is_empty()
                    });
                    // The native engine writes an automatic library product
                    // as no file at all: its code is each source target's
                    // objects under `<Target>.build`, which the link takes
                    // loose below.
                    let native = !artifact && self.native_product_built(&id, &dir, name);
                    // A declared product no package build produced
                    // leaves the app's link missing a dependency's code:
                    // the build stops naming the product.
                    if !artifact && !native {
                        return Err(Error::msg(format!(
                            "the package build has no product named {name}"
                        )));
                    }
                }
            }
            // The toolchain's linker writes no export trie for the dylibs it
            // links for iOS, so an app binary cannot bind their symbols at a
            // dynamic link; it takes the package's code statically instead.
            // Every object the build compiled is under the intermediates,
            // dependency targets included, and the app links a product's
            // whole closure: a source imports a dependency target by name -
            // OrderedCollections behind Collections - and its code is in no
            // product's archive. The graph's walk below skips the declared
            // ids, so no object enters the link twice.
            if let Some(done) = self.package_builds.get(&id) {
                let scratch = done.scratch.clone();
                self.merge_objects(&id, Some(&names), &scratch, &mut built, &mut flags.objects);
            }
        }
        for (id, names) in &graph {
            // The workspace's package graph joins every target's link:
            // the same rule - a package that does not build stops the
            // build, naming itself and the reason.
            self.build_package(id, names, configuration)
                .map_err(|e| Error::msg(format!("package {id}: {e}")))?;
            let (dir, scratch, maps) = match self.package_builds.get(id) {
                Some(done) => (done.dir.clone(), done.scratch.clone(), done.maps.clone()),
                None => continue,
            };
            flags.modules.push(dir.clone());
            let modules = dir.join("Modules");
            if modules.is_dir() {
                flags.modules.push(modules);
            }
            let includes = dir.join("include");
            if includes.is_dir() {
                flags.includes.push(includes);
            }
            let generated = module_maps(&scratch);
            // A graph package's public headers answer every compile, the way
            // Xcode hands a target the umbrella directory of every module
            // map in the workspace's graph: an angle include of a package
            // the target's phases do not declare resolves all the same.
            for map in &generated {
                flags.includes.extend(public_header_dirs(map));
            }
            flags.module_maps.extend(generated);
            for map in &maps {
                // The map of a checkout builds a module when the checkout
                // carries what its map declares: an umbrella the tree has,
                // or no umbrella at all, the headers riding beside the map.
                // A template beside a binary xcframework - MediaKit's -
                // declares an umbrella the checkout does not carry: no
                // compile can build that module, and clang reads a `-I`
                // directory's module map as that directory's own. The
                // bundle's own map answers that module from `-F`.
                if declares_missing_umbrella(map) {
                    continue;
                }
                if let Some(parent) = map.parent() {
                    flags.includes.push(parent.to_path_buf());
                }
                flags.module_maps.push(map.clone());
            }
            for framework in [dir.clone(), dir.join("PackageFrameworks")]
                .into_iter()
                .flat_map(|dir| std::fs::read_dir(dir).into_iter().flatten().flatten())
                .map(|entry| entry.path())
                .filter(|path| path.is_dir() && path.extension().is_some_and(|e| e == "framework"))
            {
                flags
                    .framework_dirs
                    .push(framework.parent().unwrap_or(dir.as_path()).to_path_buf());
                self.alias_framework(&framework);
            }
            // A binary target's framework arrives as an xcframework in the
            // build's artifacts, not as a framework beside the products:
            // one app's MediaKit is a remote binary target, and its iOS slice is
            // what a dependent's `import MediaKit` reads. The slice's directory
            // joins the framework search paths, the way Xcode's
            // XCFrameworkIntermediates answers the link. A product arrives
            // with its whole closure, and a binary target answers no product
            // name - paykit's is LibPayKit, libcore's LibCoreFfi
            // - so the scan reads every slice the build left.
            let mut found = Vec::new();
            find_xcframeworks_all(&scratch.join("artifacts"), &mut found);
            for catalog in found {
                let stem = catalog
                    .file_stem()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned();
                let spelled = format!("{stem}.xcframework");
                if dir.join(&spelled).is_dir()
                    || dir.join("PackageFrameworks").join(&spelled).is_dir()
                {
                    continue;
                }
                match xcframework_slice(&catalog, &self.arch) {
                    Ok((slice, stem)) => {
                        let framework = slice.join(format!("{stem}.framework"));
                        if framework.is_dir() {
                            self.alias_framework(&framework);
                            // A dynamic framework is loaded at launch from
                            // the bundle's Frameworks, the way Xcode embeds
                            // a package's binary framework; a static one is
                            // all in the link.
                            if is_dynamic_framework(&framework)
                                && !flags
                                    .frameworks
                                    .iter()
                                    .any(|f| f.file_name() == framework.file_name())
                            {
                                flags.frameworks.push(framework);
                            }
                        } else {
                            // The slice can be a bare archive: libcore's
                            // LibCoreFfi ships `ios-arm64/libcore_ffi.a`
                            // and no bundle, and Xcode links it through
                            // the target's library search paths. The link
                            // here reads it by path, and the archive
                            // carries the name it ships with.
                            flags.archives.extend(slice_archives(&slice, &stem));
                            // Its headers answer the importer's includes,
                            // as Xcode copies a library slice's headers
                            // into the products' include directory:
                            // iTransmission's `<libtransmission/...>`.
                            let headers = slice.join("Headers");
                            if headers.is_dir() && !flags.includes.contains(&headers) {
                                flags.includes.push(headers);
                            }
                        }
                        flags.framework_dirs.push(slice);
                    }
                    // A catalog that fails to scan is a dependency's
                    // code the link cannot read: the build stops.
                    Err(e) => return Err(Error::msg(format!("{catalog:?}: {e}"))),
                }
            }
            // A declared product's objects are already collected above, with
            // its link flags; here only the packages this target's phases do
            // not name, so no object enters the link twice.
            if !declared.contains(id) {
                self.merge_objects(id, None, &scratch, &mut built, &mut flags.objects);
            }
        }
        // Linux reads module names case-sensitively: a source's
        // `import LibCoreFfi` finds no `LibCoreFFI.swiftmodule`. Leave the
        // module under the name the import asks for.
        for (id, wanted, real) in &aliased {
            let Some(dir) = self.package_builds.get(id).map(|done| done.dir.clone()) else {
                continue;
            };
            let name = format!("{real}.swiftmodule");
            let link = dir.join(format!("{wanted}.swiftmodule"));
            if dir.join(&name).is_file() && link.symlink_metadata().is_err() {
                if let Err(e) = std::os::unix::fs::symlink(&name, &link) {
                    self.warn(format!("cannot alias {real} as {wanted}: {e}"));
                }
            }
        }
        // A package's modules reach a compile through its face: the modules
        // of the products it declares, the boundary SwiftPM gives a consumer
        // - a package's internal targets are invisible to the targets that
        // import it. A raw product directory keeps no such boundary:
        // MobileCoin vendors SwiftProtobuf as an internal target, and its
        // module, an older API whose UnknownStorage is not Sendable, answers
        // `import SwiftProtobuf` from the directory that sorts first. The
        // faces lead the search path, and the raw directories follow, so
        // every path the link reads is still there.
        let mut faces: Vec<PathBuf> = Vec::new();
        for (id, dir, products) in self
            .package_builds
            .iter()
            .map(|(id, done)| (id.clone(), done.dir.clone(), done.products.clone()))
            .collect::<Vec<(String, PathBuf, BTreeSet<String>)>>()
        {
            match self.module_face(&id, &dir, &products) {
                Ok(face) => faces.push(face),
                Err(e) => self.warn(format!("module face for {id}: {e}")),
            }
        }
        faces.sort();
        faces.dedup();
        let mut raw = std::mem::take(&mut flags.modules);
        raw.sort();
        raw.dedup();
        faces.extend(raw);
        flags.modules = faces;
        // Directory walks arrive in whatever order the filesystem keeps, and
        // the link's symbol resolution should not depend on it. The graph
        // hands the same paths to both walks, so each list is made unique.
        for list in [&mut flags.includes, &mut flags.framework_dirs] {
            list.sort();
            list.dedup();
        }
        // A dependency built for two packages leaves its module map in both
        // scratches. clang defines a module once, so one map of each name
        // enters the compile: the paths are sorted, so every compile reads
        // the same copy.
        flags.module_maps.sort();
        let mut module_names: BTreeSet<String> = BTreeSet::new();
        flags.module_maps.retain(|map| match module_map_name(map) {
            Some(name) => module_names.insert(name),
            None => true,
        });
        dedup_objects(&mut flags.objects);
        Ok(flags)
    }

    /// The modules one package's build makes visible to an importer: links
    /// to the `.swiftmodule` files of the products its manifest declares.
    /// SwiftPM's boundary — a consumer of a package sees its products, never
    /// the package's internal targets — and a raw product directory keeps no
    /// such boundary: MobileCoin vendors SwiftProtobuf as an internal target,
    /// and its module, an older API whose `UnknownStorage` is not `Sendable`,
    /// sits in the graph beside the real SwiftProtobuf product, in a
    /// directory that sorts first. The face names only what an importer is
    /// given: the product's module, and the aliases a source's import spells.
    fn module_face(&self, id: &str, dir: &Path, products: &BTreeSet<String>) -> Result<PathBuf> {
        let face = self.packages.join("faces").join(id);
        std::fs::create_dir_all(&face)?;
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            let name = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            let Some(module) = name.strip_suffix(".swiftmodule") else {
                continue;
            };
            if products.contains(module) && face.join(&name).symlink_metadata().is_err() {
                std::os::unix::fs::symlink(&path, face.join(&name))?;
            }
        }
        // A framework product carries its module under `Modules`; an importer
        // reads that directory the same way.
        let modules = dir.join("Modules");
        if modules.is_dir() && face.join("Modules").symlink_metadata().is_err() {
            std::os::unix::fs::symlink(&modules, face.join("Modules"))?;
        }
        Ok(face)
    }

    /// macOS answers a framework's include in any case: its filesystem is
    /// case-insensitive, so an app's `#include <openssl/provider.h>` finds
    /// `OpenSSL.framework` through the framework's headers. Linux is
    /// case-sensitive: leave an alias beside the framework for the include's
    /// spelling.
    fn alias_framework(&mut self, framework: &Path) {
        let stem = framework
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let lower = stem.to_lowercase();
        if lower == stem {
            return;
        }
        let alias = framework.with_file_name(format!("{lower}.framework"));
        if alias.symlink_metadata().is_ok() {
            return;
        }
        if let Err(e) =
            std::os::unix::fs::symlink(framework.file_name().unwrap_or_default(), &alias)
        {
            self.warn(format!(
                "cannot alias {stem} for its lowercase includes: {e}"
            ));
        }
    }

    /// The products a package's manifest declares, read from
    /// `swift package describe --type json`.
    fn manifest_products(&mut self, id: &str) -> Vec<String> {
        let Ok(root) = self.package_root(id) else {
            return Vec::new();
        };
        self.describe_products(&root)
    }

    /// The products the manifest at a package root declares.
    fn describe_products(&mut self, root: &Path) -> Vec<String> {
        let value = self.describe_json(root);
        value["products"]
            .as_array()
            .map(|list| {
                list.iter()
                    .filter_map(|product| product["name"].as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// A package root's `swift package describe --type json`, read once.
    /// The graph's walks ask one manifest for products, dependencies and
    /// names, and every ask reads the same answer; a manifest that fails to
    /// load is cached as the null it answered, so a broken manifest costs
    /// the build one spawn, not one per walk. A root that is not checked out
    /// yet is not cached: resolution clones it later in the build, and its
    /// manifest then answers.
    fn describe_json(&mut self, root: &Path) -> serde_json::Value {
        if let Some(known) = self.describes.get(root) {
            return known.clone();
        }
        let value = toolchain::swift_binary()
            .ok()
            .and_then(|swift| {
                Command::new(&swift)
                    .args([
                        "package",
                        "--package-path",
                        &root.display().to_string(),
                        "describe",
                        "--type",
                        "json",
                    ])
                    .env_remove("SDKROOT")
                    .output()
                    .ok()
            })
            .and_then(|output| serde_json::from_slice::<serde_json::Value>(&output.stdout).ok())
            .unwrap_or(serde_json::Value::Null);
        if !value.is_null() || root.join("Package.swift").is_file() {
            self.describes.insert(root.to_path_buf(), value.clone());
        }
        value
    }

    /// The local packages the manifest at a root depends on: the directories
    /// `describe` answers for a `.package(path:)` dependency. A remote
    /// dependency answers no path - SwiftPM resolves it under no directory
    /// here, and the graph's walk never enters it.
    fn describe_local_deps(&mut self, root: &Path) -> Vec<PathBuf> {
        let value = self.describe_json(root);
        value["dependencies"]
            .as_array()
            .map(|list| {
                list.iter()
                    .filter_map(|dependency| dependency["path"].as_str())
                    .map(PathBuf::from)
                    .filter(|dir| dir.join("Package.swift").is_file())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Every package root the build's graph reaches: the workspace's member
    /// packages and the package beside the workspace, the project's local
    /// package references, and the local packages each of them declares.
    /// Xcode's one graph sees them all - one app's `Modules` is reached by
    /// no workspace member and no project reference, only by the repo-root
    /// package's `.package(path: "Modules")`. Remote checkouts resolve their
    /// dependencies under SwiftPM's own scratch, and the walk never enters.
    fn package_graph(&mut self) -> Vec<PathBuf> {
        let mut roots = self.workspace_packages.clone();
        let locals: Vec<PathBuf> = self
            .root
            .package_references()
            .iter()
            .filter_map(|package| self.reference_dir(package))
            .collect();
        roots.extend(locals);
        let mut seen: BTreeSet<PathBuf> = roots.iter().cloned().collect();
        let mut i = 0;
        while i < roots.len() {
            for dep in self.describe_local_deps(&roots[i]) {
                if seen.insert(dep.clone()) {
                    roots.push(dep);
                }
            }
            i += 1;
        }
        roots
    }

    /// The package whose manifest declares a product, and the name it spells
    /// there. A reference's own manifest answers first, then the local
    /// packages it reaches: Xcode resolves a product name through the whole
    /// graph, and `swift build --product` answers only the spelling the
    /// declaring manifest gives.
    fn product_owner(&mut self, id: &str, name: &str) -> Option<(String, String)> {
        let root = self.package_root(id).ok()?;
        let mut roots = vec![root];
        let mut seen: BTreeSet<PathBuf> = roots.iter().cloned().collect();
        let mut i = 0;
        while i < roots.len() {
            for dep in self.describe_local_deps(&roots[i]) {
                if seen.insert(dep.clone()) {
                    roots.push(dep);
                }
            }
            i += 1;
        }
        for root in &roots {
            let real = self
                .describe_products(root)
                .into_iter()
                .find(|product| product.eq_ignore_ascii_case(name));
            if let Some(real) = real {
                return Some((self.graph_root_id(root), real));
            }
        }
        None
    }

    /// The id the build records one graph root's products under: the
    /// reference whose directory it is answers its own id, so a package is
    /// built once, under the key its declarations use; a package no
    /// reference names takes the workspace's synthetic id, and its directory
    /// joins the roots `build_package` reads.
    fn graph_root_id(&mut self, root: &Path) -> String {
        let references: Vec<(String, PathBuf)> = self
            .root
            .package_references()
            .iter()
            .filter_map(|package| Some((package.id().to_owned(), self.reference_dir(package)?)))
            .collect();
        if let Some((id, _)) = references.iter().find(|(_, dir)| dir == root) {
            return id.clone();
        }
        let id = format!(
            "workspace:{}",
            root.file_name().unwrap_or_default().to_string_lossy()
        );
        self.workspace_roots
            .entry(id.clone())
            .or_insert_with(|| root.to_path_buf());
        id
    }

    /// The directory one reference's code lives in, named without a clone:
    /// a local reference spells its own path, a remote one lives under the
    /// build's checkouts, named by its identity. `package_root` clones the
    /// checkout a build needs; the graph's walks name the directory and
    /// leave it where it is.
    fn reference_dir(&self, package: &pbxproj::PackageReference) -> Option<PathBuf> {
        match package.requirement() {
            Requirement::Path(path) => Some(pbxproj::normalize(&self.root.src_root().join(path))),
            _ => package.repository_url().map(|url| {
                self.packages
                    .join("checkouts")
                    .join(pbxproj::package_identity(url))
            }),
        }
    }

    /// The objects of a package's build, minus the targets an earlier
    /// package build of this link already compiled. A package builds the
    /// targets of its dependencies into its own intermediates - swift-log's
    /// Logging.build sits inside paykit's scratch, beside the
    /// SwiftProtobuf.build of the vendored copy - and one module's objects
    /// enter one link's line once: loose objects are always linked, and two
    /// copies of a module define its symbols twice. Xcode's one graph builds
    /// each target once, and the build keeps that answer per link: every
    /// binary statically links the package code it imports, the same as
    /// Xcode's app links its frameworks' code, and an archive's members are
    /// read on demand, so a target that wants two products sharing a module
    /// takes the objects once. The unified pins give the merge its
    /// safety: a dependency's copy in two scratches is built from one
    /// source, so any scratch's answer is the same code.
    ///
    /// `products` names what the link wants of package `id`: its targets and
    /// every target they depend on are the code a native build's scratch
    /// gives the link, and nothing else in it - the executables, tests and
    /// plugin tools a build of the package's other products left there.
    /// swift-protobuf's scratch keeps the vendored `protoc` compiler's
    /// objects, whose code needs an abseil no product carries. With no
    /// products named, the package's library products are what it owes.
    fn merge_objects(
        &mut self,
        id: &str,
        products: Option<&BTreeSet<String>>,
        scratch: &Path,
        built: &mut BTreeSet<String>,
        out: &mut Vec<PathBuf>,
    ) {
        let mut targets: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
        collect_objects(
            &scratch.join("out/Intermediates.noindex"),
            None,
            &mut targets,
        );
        // The native build system's objects: the triple's directory, in the
        // configuration's, in each target's build directory.
        let mut native: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
        collect_objects(&scratch.join(toolchain::IOS_TRIPLE), None, &mut native);
        let linked = self
            .package_describe(id)
            .and_then(|describe| linked_targets(scratch, &product_roots(&describe, products)));
        for (target, objects) in native {
            let name = target.strip_suffix(".build").unwrap_or(&target);
            if linked.as_ref().is_none_or(|linked| linked.contains(name)) {
                targets.entry(target).or_default().extend(objects);
            }
        }
        for (target, objects) in targets {
            if built.insert(target) {
                out.extend(objects);
            }
        }
    }

    /// The `swift package describe` answer of package `id`'s manifest.
    fn package_describe(&mut self, id: &str) -> Option<serde_json::Value> {
        let root = match self.workspace_roots.get(id) {
            Some(root) => root.clone(),
            None => self.package_root(id).ok()?,
        };
        let root = std::path::absolute(&root).ok()?;
        Some(self.describe_json(&root))
    }

    /// Build one package's products with `swift build` and the bundle's iOS
    /// SDK, answering from the record of a build that has built them all.
    fn build_package(
        &mut self,
        id: &str,
        names: &BTreeSet<String>,
        configuration: toolchain::Configuration,
    ) -> Result<PathBuf> {
        // A product owned by a workspace's own package builds from the
        // member's directory, not a checkout under SourcePackages.
        let root = match self.workspace_roots.get(id) {
            Some(root) => root.clone(),
            None => self.package_root(id)?,
        };
        // swift build runs in the package's own directory and resolves
        // every path it is given from there: the root goes absolute, so
        // `--package-path` names this package and not a directory the
        // checkout carries inside itself.
        let root = std::path::absolute(&root)
            .map_err(|e| Error::msg(format!("cannot name {}: {e}", root.display())))?;
        if let Some(done) = self.package_builds.get(id) {
            if names.is_subset(&done.products) {
                return Ok(done.dir.clone());
            }
        }
        // A package whose targets are all binary has nothing to compile: its
        // products are the XCFrameworks resolution downloads into the
        // scratch's artifacts, where the product lookup and the slice scan
        // find them. The native engine refuses such a package outright ("The
        // package does not contain a buildable target"), so it is resolved,
        // not built.
        if self.binary_only(&root) {
            return self.resolve_binary_package(id, &root, names, configuration);
        }
        // SwiftBuild spawns the resource tools from the package root, and
        // Linux carries xcstringstool: the real compiler is placed in the
        // checkouts of this build, so a package's string catalogs compile
        // for its resources. Every checkout of the graph is armed, because a
        // package's build compiles the targets of its dependencies too, from
        // their roots. A path package is the project's own directory, and is
        // left untouched.
        let exe = match &self.tool_program {
            Some(program) => program.clone(),
            None => std::env::current_exe()?,
        };
        if root.starts_with(&self.packages) {
            resourcetools::install_all(&self.packages.join("checkouts"), &exe)?;
        }
        // A package's build is armed like a checkout's: SwiftPM's nested
        // checkouts under its scratch carry the same submodule symlinks and
        // host guards the build reads.
        self.arm_scratch_checkouts(
            &self
                .packages
                .join("build")
                .join(root.file_name().unwrap_or_default()),
        )?;
        // Rebuilding one package for more products keeps the first ones: the
        // build is with the union, so no product is lost from the record.
        let all: BTreeSet<String> = match self.package_builds.get(id) {
            Some(done) => names.union(&done.products).cloned().collect(),
            None => names.clone(),
        };
        let scratch = std::path::absolute(
            self.packages
                .join("build")
                .join(root.file_name().unwrap_or_default()),
        )
        .map_err(|e| Error::msg(format!("cannot name the build directory: {e}")))?;
        // A checkout under SourcePackages belongs to the build, and its
        // dependencies resolve as the workspace resolved them; a path
        // package is the project's own directory, whose manifest and
        // resolution are inputs the build reads as they are.
        if root.starts_with(&self.packages) {
            self.unify_pins(&root, &scratch);
        }
        // A package's dependencies are checked out under its scratch, and
        // the package's build spawns the tools from those roots too. The
        // scratch lives in the build's own tree, so it is armed for every
        // root - a workspace's own package, with its dependencies checked
        // out under its scratch, included.
        if let Ok(nested) = std::fs::read_dir(scratch.join("checkouts")) {
            for checkout in nested.flatten() {
                resourcetools::install(&checkout.path(), &exe)?;
            }
        }
        let swift = toolchain::swift_binary()?;
        let platforms = self.sdk.bundle.join("Developer/Platforms");
        // The engine builds the closure of the last `--product` of one
        // invocation and keeps what the earlier runs wrote, so a package's
        // products are built one per run: every product's closure joins the
        // scratch, and a product's dependency targets come with it -
        // Collections brings OrderedCollections, the way Xcode builds the
        // closure of every product a target declares.
        // An automatic library product cannot be named to `--product`:
        // SwiftPM then builds every target the package has, its plugins'
        // host tools included - swift-docc-plugin's snippet-extract-tool,
        // which links for Linux with the iOS toolset's flags and fails. Such
        // a product is built as its own targets, each with its closure.
        let describe = self.describe_json(&root);
        let selectors: BTreeSet<(&'static str, String)> = all
            .iter()
            .flat_map(|name| build_selectors(&describe, name))
            .collect();
        // A run whose command and sources are as they were is SwiftPM's own
        // no-op, and a second or more of manifest and plan loading for
        // nothing: it is skipped. Xcode's own macros expand in this build's
        // program, so a program that changed runs every package again.
        let program = [exe.as_path(), swift.as_path()]
            .map(|path| {
                std::fs::metadata(path)
                    .and_then(|meta| meta.modified())
                    .map(|time| format!("{time:?}"))
                    .unwrap_or_default()
            })
            .join(" ");
        let frameworks = package_frameworks(
            &[root.as_path(), &scratch.join("artifacts")],
            &scratch,
            &self.arch,
        );
        let mut read = None;
        for (flag, name) in &selectors {
            let mut cmd = Command::new(&swift);
            cmd.args(toolchain::build_args(
                &root,
                toolchain::IOS_TRIPLE,
                configuration,
                &swift_package_args(),
            ));
            cmd.arg("--scratch-path").arg(&scratch).arg(flag).arg(name);
            if let Some(dir) = &frameworks {
                cmd.args(["-Xcc", "-F", "-Xcc"]).arg(dir);
            }
            // SwiftBuild 6.4 registers one node for a target's objects at
            // two paths, so every build of a package's product stops at
            // "Multiple commands produce .../<Target>.build/Objects-normal/
            // arm64/<File>.o" - for every package shape, with fresh scratch
            // and with the caching, parallelism, and service knobs turned
            // off. The native engine has no such duplicate: it writes the
            // same objects under the triple's directory, whose layout the
            // product, module map, and object scans read beside SwiftBuild's.
            cmd.arg("--build-system").arg("native");
            cmd.current_dir(&root);
            // An inherited macOS SDKROOT makes the driver pick the wrong target.
            cmd.env_remove("SDKROOT");
            // SwiftBuild registers the platforms it finds in the toolchain's
            // developer directory, and the Swift toolchain's carries none on
            // Linux: the bundle's own platform manifests are added through
            // this variable, the way Xcode's extra platform folders are on
            // macOS.
            cmd.env("XCODE_EXTRA_PLATFORM_FOLDERS", &platforms);
            let built = scratch.join(format!(
                "xtool-built{flag}-{}",
                name.replace(['/', ' '], "_")
            ));
            let signature = buildcache::signature(&cmd, &[&program]);
            if self.cache.borrow_mut().is_fresh(&signature, &[&built]) {
                continue;
            }
            self.cache.borrow_mut().forget(&built);
            run(&mut cmd, "swift build")?;
            // What the run read: the package's sources and those of the
            // dependencies its scratch checked out - which the first run
            // checks out.
            let read = read.get_or_insert_with(|| {
                let mut files = buildcache::sources(&root);
                files.extend(buildcache::sources(&scratch.join("checkouts")));
                files
            });
            buildcache::write_if_changed(&built, b"")?;
            self.cache
                .borrow_mut()
                .record(&built, signature, read.iter().cloned());
        }
        let dir = product_dir(&scratch, configuration)?;
        self.package_builds.insert(
            id.to_owned(),
            PackageBuild {
                dir: dir.clone(),
                scratch: scratch.clone(),
                maps: source_module_maps(&root, &describe),
                products: all,
            },
        );
        Ok(dir)
    }

    /// Whether the native engine built `product` of package `id` into `dir`:
    /// every source target the manifest names for it has its `<Target>.build`
    /// directory of objects there. An automatic library product has no file
    /// of its own in that layout.
    fn native_product_built(&mut self, id: &str, dir: &Path, product: &str) -> bool {
        let root = match self.workspace_roots.get(id) {
            Some(root) => root.clone(),
            None => match self.package_root(id) {
                Ok(root) => root,
                Err(_) => return false,
            },
        };
        let Ok(root) = std::path::absolute(&root) else {
            return false;
        };
        native_targets_built(&self.describe_json(&root), dir, product)
    }

    /// Whether every target the manifest at `root` declares is a binary
    /// target. A manifest that fails to describe itself is not binary-only:
    /// its build reports the failure.
    fn binary_only(&mut self, root: &Path) -> bool {
        all_binary_targets(&self.describe_json(root))
    }

    /// Fetch a binary-only package's artifacts into the scratch a build of it
    /// would use, and record it as built: its products are those artifacts.
    fn resolve_binary_package(
        &mut self,
        id: &str,
        root: &Path,
        names: &BTreeSet<String>,
        configuration: toolchain::Configuration,
    ) -> Result<PathBuf> {
        let scratch = std::path::absolute(
            self.packages
                .join("build")
                .join(root.file_name().unwrap_or_default()),
        )
        .map_err(|e| Error::msg(format!("cannot name the build directory: {e}")))?;
        let mut cmd = Command::new(toolchain::swift_binary()?);
        cmd.arg("package")
            .arg("--package-path")
            .arg(root)
            .arg("--scratch-path")
            .arg(&scratch)
            .arg("resolve")
            .current_dir(root)
            .env_remove("SDKROOT");
        run(&mut cmd, "swift package resolve")?;
        // The products directory a build would write: empty, so a lookup of a
        // product file beside the build finds none and turns to the artifact.
        let dir = scratch.join(configuration.as_str());
        std::fs::create_dir_all(&dir)?;
        let products = match self.package_builds.get(id) {
            Some(done) => names.union(&done.products).cloned().collect(),
            None => names.clone(),
        };
        let maps = source_module_maps(root, &self.describe_json(root));
        self.package_builds.insert(
            id.to_owned(),
            PackageBuild {
                dir: dir.clone(),
                scratch,
                maps,
                products,
            },
        );
        Ok(dir)
    }

    /// One checkout's resolution, pinned to the workspace's. Xcode resolves
    /// the graph's packages in one workspace: swift-log is checked out once,
    /// at the version the workspace's file pins, and every archive that
    /// embeds its objects carries the same code. Here each package builds in
    /// its own SwiftPM workspace, and a manifest that wants swift-log
    /// "from: 1.4.0" answers it on its own - paykit's checkout pinned
    /// 1.5.2 while the workspace pinned 1.4.0 - so two versions of one
    /// module reach a link's line: AppUI's objects load libLogging.a's
    /// Logging.o for what they reference, paykit's objects load the copy
    /// inside libMobileCoinCore.a for the symbols 1.4.0 has no answer to,
    /// and every symbol the two copies define arrives twice. The workspace's
    /// pins are written over the checkout's resolved file - a manifest's own
    /// range answers them, the way Xcode's one graph answered them - and the
    /// scratch's resolution state, which keeps the checkouts of the last
    /// run's pins, is dropped so the file is what SwiftPM reads.
    fn unify_pins(&mut self, root: &Path, scratch: &Path) {
        if !self.pins_loaded {
            self.pin_states = resolved_pins(self.root)
                .into_iter()
                .filter_map(|(identity, state)| state.is_object().then_some((identity, state)))
                .collect();
            self.pins_loaded = true;
        }
        if self.pin_states.is_empty() {
            return;
        }
        let file = root.join("Package.resolved");
        let Ok(text) = std::fs::read_to_string(&file) else {
            return;
        };
        let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&text) else {
            return;
        };
        let states = self.pin_states.clone();
        // Once for a checkout at one revision and one set of the workspace's
        // pins: SwiftPM resolves the pins the merge dropped afresh, and writes
        // them back, and a merge that dropped them again on every build took
        // SwiftPM's state from under it each time - ringrtc's WebRTC was
        // unpacked again, and everything that reads it compiled again.
        let marker = scratch.join("xtool-unified-pins");
        let key = format!(
            "1\n{}\n{}",
            self.git(root, &["rev-parse", "HEAD"])
                .unwrap_or_default()
                .trim(),
            serde_json::to_string(&states).unwrap_or_default()
        );
        if std::fs::read_to_string(&marker).is_ok_and(|unified| unified == key) {
            return;
        }
        let unified = || {
            let _ = std::fs::create_dir_all(scratch);
            let _ = std::fs::write(&marker, &key);
        };
        if !merge_pin_states(&mut value, &states) {
            unified();
            return;
        }
        let Ok(text) = serde_json::to_string_pretty(&value) else {
            return;
        };
        if let Err(e) = std::fs::write(&file, text + "\n") {
            self.warn(format!("{}: {e}", file.display()));
            return;
        }
        unified();
        // The state carries the resolution the last run made, and SwiftPM
        // keeps a checkout its manifest still answers: the rewritten file
        // reaches the build only with the state dropped from under it.
        let _ = std::fs::remove_file(scratch.join("workspace-state.json"));
    }

    /// The checkout of one package reference: cloned into the build's
    /// SourcePackages and checked out to the commit its pins and requirement
    /// name. A local reference is the directory it names.
    fn package_root(&mut self, id: &str) -> Result<PathBuf> {
        // A package is checked out at its pin once a build: every target
        // that links one of its products asks for the same root.
        if let Some(root) = self.package_roots.get(id) {
            return Ok(root.clone());
        }
        let root = self.check_out_package(id)?;
        self.package_roots.insert(id.to_owned(), root.clone());
        Ok(root)
    }

    fn check_out_package(&mut self, id: &str) -> Result<PathBuf> {
        let Some(package) = self.root.package_reference(id) else {
            return Err(Error::msg(format!("package reference {id} is missing")));
        };
        if let Requirement::Path(path) = package.requirement() {
            return Ok(pbxproj::normalize(&self.root.src_root().join(path)));
        }
        let url = package
            .repository_url()
            .ok_or_else(|| Error::msg(format!("package reference {id} names no repository")))?;
        let identity = pbxproj::package_identity(url);
        let checkout = self.packages.join("checkouts").join(&identity);
        if !checkout.join(".git").is_dir() {
            std::fs::create_dir_all(checkout.parent().unwrap_or(Path::new(".")))?;
            self.git(
                Path::new("."),
                &["clone", "--quiet", url, &checkout.display().to_string()],
            )?;
        }
        let requirement = package.requirement();
        let revision = match self.pins.get(&identity) {
            Some(revision) => Some(revision.clone()),
            None => match &requirement {
                Requirement::Revision(revision) => Some(revision.clone()),
                Requirement::Branch(branch) => Some(format!("refs/remotes/origin/{branch}")),
                Requirement::Exact(_)
                | Requirement::UpToNextMajor(_)
                | Requirement::UpToNextMinor(_) => {
                    let list = self.git(&checkout, &["tag", "--list"])?;
                    let tags: Vec<String> = list.lines().map(str::to_owned).collect();
                    pick_tag(&tags, &requirement).map(|tag| format!("refs/tags/{tag}"))
                }
                Requirement::Path(_) | Requirement::AnyVersion => None,
            },
        };
        if let Some(revision) = revision {
            self.check_out(&checkout, &revision)?;
        }
        // A checkout whose repository carries submodules needs them filled:
        // libwebp-Xcode's public headers are symlinks into its libwebp
        // submodule, and an uninitialized submodule breaks every include
        // that reads one, so its C build cannot start. The checkout walks
        // the revision once, and a submodule left from a previous checkout
        // sits at its recorded pointer, not at the new one's.
        if checkout.join(".gitmodules").is_file() {
            self.git(
                &checkout,
                &["submodule", "update", "--init", "--recursive", "--force"],
            )?;
        }
        Ok(checkout)
    }

    /// The care the graph's checkouts get, given to the checkouts SwiftPM
    /// wrote under a scratch: a nested checkout's headers can live in a
    /// submodule - sdwebimagewebpcoder builds libwebp-Xcode, whose
    /// `include/webp` is symlinks into its libwebp submodule, and SSK's
    /// compile reads those headers.
    fn arm_scratch_checkouts(&mut self, scratch: &Path) -> Result<()> {
        let dir = scratch.join("checkouts");
        for checkout in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = checkout.path();
            if path.join(".gitmodules").is_file() {
                self.git(
                    &path,
                    &["submodule", "update", "--init", "--recursive", "--force"],
                )?;
            }
        }
        Ok(())
    }

    /// Move a checkout to one revision, fetching from the origin when the
    /// clone predates it: a pin to a newer commit is real when a package is
    /// updated between builds.
    fn check_out(&mut self, checkout: &Path, revision: &str) -> Result<()> {
        let probe = format!("{revision}^{{commit}}");
        if self.git(checkout, &["cat-file", "-e", &probe]).is_err() {
            let name = revision
                .trim_start_matches("refs/tags/")
                .trim_start_matches("refs/remotes/origin/");
            let _ = self.git(checkout, &["fetch", "--quiet", "origin", name]);
            let _ = self.git(checkout, &["fetch", "--quiet", "origin"]);
        }
        self.git(checkout, &["checkout", "--quiet", "--detach", revision])?;
        Ok(())
    }

    /// One git command, reported by the arguments it ran with.
    fn git(&self, dir: &Path, args: &[&str]) -> Result<String> {
        let git = toolchain::which("git")
            .ok_or_else(|| Error::msg("git is not installed; packages are cloned with it"))?;
        let mut cmd = Command::new(&git);
        cmd.arg("-C").arg(dir).args(args);
        tracing::debug!("git: {cmd:?}");
        let out = cmd
            .output()
            .map_err(|e| Error::msg(format!("cannot run git: {e}")))?;
        if !out.status.success() {
            return Err(Error::msg(format!(
                "git {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// Copy the package products built as dynamic libraries into the bundle,
    /// where the link's `@executable_path/Frameworks` rpath finds them.
    fn embed_dylibs(&self, dir: &Path) -> Result<()> {
        if self.pkgs.dylibs.is_empty() && self.pkgs.frameworks.is_empty() {
            return Ok(());
        }
        let frameworks = dir.join("Frameworks");
        std::fs::create_dir_all(&frameworks)?;
        for dylib in &self.pkgs.dylibs {
            buildcache::copy_if_changed(
                dylib,
                &frameworks.join(dylib.file_name().unwrap_or_default()),
            )?;
        }
        for framework in &self.pkgs.frameworks {
            copy_tree(
                framework,
                &frameworks.join(framework.file_name().unwrap_or_default()),
            )?;
        }
        Ok(())
    }

    /// A framework bundle publishes its public headers under `Headers`, and
    /// when the header named for the product is among them, the umbrella
    /// module map under `Modules`, the layout a dependent's
    /// `#include <Name/Name.h>` and clang module import read.
    ///
    /// CocoaPods writes a pod's module map itself and names it with
    /// MODULEMAP_FILE. A pod's map declares submodules and link directives
    /// an umbrella alone does not - MediaRTC's RTCCore, which its own
    /// sources import - so the framework ships the map the build settings
    /// name. The headers it reads are the names its Headers phase copies.
    fn framework_headers(&self, target: &Target, settings: &Settings, dir: &Path) -> Result<()> {
        let headers = dir.join("Headers");
        std::fs::create_dir_all(&headers)?;
        for path in target.public_headers(settings) {
            publish_header(&path, &headers.join(path.file_name().unwrap_or_default()))?;
        }
        // A private header goes to `PrivateHeaders`, which clang searches for
        // the headers a framework module map names: MediaRTC's map
        // declares its RTCCore module on `rtccore.h`, private in its Headers
        // phase, and its own sources import that module.
        let private_headers = target.private_headers(settings);
        if !private_headers.is_empty() {
            let private = dir.join("PrivateHeaders");
            std::fs::create_dir_all(&private)?;
            for path in private_headers {
                publish_header(&path, &private.join(path.file_name().unwrap_or_default()))?;
            }
        }
        let module = module_name(&settings.product_name());
        let map = settings
            .raw("MODULEMAP_FILE")
            .and_then(|value| value.as_string())
            .map(|text| PathBuf::from(settings.expand(text, 0)))
            .map(|map| {
                if map.is_absolute() {
                    map
                } else {
                    // The pod's settings spell the path beside its SRCROOT,
                    // the directory that holds the project - not beside the
                    // .xcodeproj bundle itself, which is one level deeper.
                    target.project().src_root().join(&map)
                }
            })
            .filter(|map| map.is_file());
        if let Some(map) = map {
            let modules = dir.join("Modules");
            std::fs::create_dir_all(&modules)?;
            buildcache::write_if_changed(&modules.join("module.modulemap"), &std::fs::read(&map)?)?;
            return Ok(());
        }
        if headers.join(format!("{module}.h")).is_file() {
            let modules = dir.join("Modules");
            std::fs::create_dir_all(&modules)?;
            buildcache::write_if_changed(
                &modules.join("module.modulemap"),
                format!(
                    "framework module {module} {{\n  umbrella header \"{module}.h\"\n\n  export *\n  module * {{ export * }}\n}}\n"
                )
                .as_bytes(),
            )?;
        }
        Ok(())
    }

    /// Compile, link and bundle an app, app extension or framework.
    ///
    /// The phases run in the order the project lists them, so a script phase
    /// writes into the bundle the phases after it read from. The binary is
    /// linked after them all, which is where Xcode's own ordering puts it for
    /// the phases a project actually writes.
    fn bundle(
        &mut self,
        target: &Target,
        settings: &Settings,
        work: &Path,
        package: PackageType,
    ) -> Result<Product> {
        let product = settings.product_name();
        if product.is_empty() {
            return Err(Error::msg(format!(
                "target {} declares no PRODUCT_NAME",
                target.name()
            )));
        }
        let suffix = match package {
            PackageType::App => "app",
            PackageType::Extension => "appex",
            PackageType::Framework => "framework",
            PackageType::Bundle => "bundle",
        };
        let file_name = target
            .product_file_name()
            .unwrap_or_else(|| format!("{product}.{suffix}"));
        // A target that names its own build directory — CocoaPods gives each
        // pod one — keeps its product there, where the search paths of the
        // targets reading it point.
        let products = settings
            .built_products()
            .map(PathBuf::from)
            .unwrap_or_else(|| self.products.clone());
        let dir = products.join(&file_name);
        std::fs::create_dir_all(&dir)?;
        let executable = settings.executable_name();
        let layout = Layout::bundle(&dir, &executable, settings.info_plist().as_deref());

        // A framework's Swift compile reads its own module map through the
        // framework search path, so the map and the headers it names are in
        // place before the first compile, whatever order the project lists
        // its phases in. The Headers phase below publishes them again, and
        // publishing the same link twice is nothing.
        if package == PackageType::Framework {
            self.framework_headers(target, settings, &dir)?;
        }

        // The frameworks phase links what a target imports, and a framework
        // the build produces must exist before anything compiles against it:
        // Xcode's implicit dependencies run before any compile, so the
        // bundle a `import Name` reads is written by the time the first
        // source starts.
        let links = target.links(settings);
        self.build_implicit(&links, settings.configuration())?;
        process_xcframeworks(&links, settings, &self.arch)?;

        // A target's dependencies build before its sources, the way Xcode
        // orders the scheme graph: CocoaPods' aggregate Pods-ServiceKit
        // carries no sources and links no framework of its own - its pod
        // targets, MediaRTC among them, reach the build through the
        // dependency edges the project carries, and SSK's first compile
        // reads the products they write.
        let project = target.project();
        for dependency in target.dependencies() {
            match dependency {
                Dependency::Target(id) => {
                    if let Some(owner) = project.target_by_id(&id) {
                        self.build_target(&owner, Some(settings.configuration()))?;
                    }
                }
                Dependency::Project {
                    project: nested,
                    target: name,
                } => {
                    let opened = self.opened(&nested)?;
                    let owner = opened
                        .targets()
                        .into_iter()
                        .find(|candidate| candidate.name() == name)
                        .ok_or_else(|| {
                            Error::msg(format!("{} has no target {name}", nested.display()))
                        })?;
                    self.build_target_in(&nested, owner.id(), Some(settings.configuration()))?;
                }
            }
        }

        // The phases run in the order the project lists them, and a target's
        // Swift compiles inside its Sources phase: the interface header that
        // compile writes under `Generated` answers the Objective-C sources'
        // `#import <Module-Swift.h>`, and the object it writes joins the link
        // below. A framework's compile also emits the Swift module, the file
        // `import Name` reads from the bundle's `Modules`, spelled for the
        // platform the name Xcode gives it there. CocoaPods lists a pod's
        // Headers and scripts before its Sources, and the pod's own sources
        // read what those write - MediaRTC imports the RTCCore module
        // its module map declares, and WebRTC from the slice its
        // XCFrameworks script copies - so Xcode's list order is the order.
        let module = (package == PackageType::Framework).then(|| {
            dir.join("Modules")
                .join(format!("{}.swiftmodule", module_name(&product)))
                .join(format!(
                    "{}.swiftmodule",
                    swift_target_stem(&triple(&self.arch, &settings.deployment_target()))
                ))
        });
        let swift = self.swift_sources(target, settings, work)?;
        // A bundle whose Swift imports App Intents carries the metadata the
        // system registers its intents from, extracted after the link.
        let intents = imports_app_intents(&swift);
        let mut const_values = Vec::new();
        let mut objects = Vec::new();
        let mut copied_resources = false;
        for phase in target.phases() {
            match phase {
                Phase::Sources { .. } => {
                    if !swift.is_empty() {
                        let job = self.job(target, settings, work);
                        let compiled = job.compile_swift(
                            &swift,
                            &module_name(&settings.product_name()),
                            module.as_deref(),
                            intents,
                        )?;
                        objects.extend(compiled.objects);
                        const_values = compiled.const_values;
                    }
                    let mut batch = Vec::new();
                    for source in target.sources(settings) {
                        match source.kind {
                            // Swift, and the Swift an intent definition
                            // generated, compiled above.
                            FileType::Swift | FileType::IntentDefinition => {}
                            // metal compiles the source to an AIR
                            // module; metallib links the modules into the
                            // bundle's metallib below.
                            FileType::Metal => {
                                let air =
                                    work.join(object_name(&source.path).replace(".o", ".air"));
                                self.spawn_tool_cached(
                                    "metal",
                                    &[
                                        "-target".to_owned(),
                                        triple("air64", &settings.deployment_target()),
                                        "-c".to_owned(),
                                        source.path.display().to_string(),
                                        "-o".to_owned(),
                                        air.display().to_string(),
                                    ],
                                    vec![source.path.clone()],
                                    &[&air],
                                )?;
                                self.air.push(air);
                            }
                            _ => self.compile_source(target, source, settings, work, &mut batch)?,
                        }
                    }
                    objects.extend(self.job(target, settings, work).compile_all(batch)?);
                }
                // The links were collected, and their producers built,
                // before anything compiled.
                Phase::Frameworks { .. } => {}
                Phase::Resources { .. } => {
                    self.copy_resources(target, settings, &dir, work)?;
                    copied_resources = true;
                }
                Phase::CopyFiles { .. } => self.copy_files(target, settings, &dir)?,
                Phase::ShellScript {
                    name,
                    script,
                    input_files,
                    output_files,
                    always_out_of_date,
                } => {
                    let phase = ScriptPhase {
                        name: &name,
                        script: &script,
                        input_files: &input_files,
                        output_files: &output_files,
                        always_out_of_date,
                    };
                    self.run_script_phase(&phase, settings, &layout, work)?;
                }
                // A framework publishes its public headers and module map.
                Phase::Headers { .. } if package == PackageType::Framework => {
                    self.framework_headers(target, settings, &dir)?;
                }
                // An app build installs no headers outside a framework.
                Phase::Headers { .. } => {}
                // A phase kind this build does not model runs no code: a
                // build that quietly drops one ships a product whose
                // phase never ran, so the kind is named and the build
                // stops.
                Phase::Other { isa } => {
                    return Err(Error::msg(format!(
                        "{} carries a {isa} phase this build does not model",
                        target.name()
                    )));
                }
            }
        }

        // Synchronized membership can supply resources even when the target
        // has no explicit resources phase.
        if !copied_resources {
            self.copy_resources(target, settings, &dir, work)?;
        }

        // The Metal sources compiled to AIR modules above; metallib links
        // them into the bundle's metallib, the library makeDefaultLibrary
        // reads.
        if !self.air.is_empty() {
            let mut args: Vec<String> = self.air.iter().map(|p| p.display().to_string()).collect();
            let metallib = dir.join("default.metallib");
            args.extend(["-o".to_owned(), metallib.display().to_string()]);
            self.spawn_tool_cached("metallib", &args, self.air.clone(), &[&metallib])?;
        }
        self.air.clear();

        let binary = dir.join(&executable);
        // A framework's binary is a dynamic library, entered through the path
        // the programs that link it name it by.
        let install_name =
            (package == PackageType::Framework).then(|| format!("@rpath/{file_name}/{executable}"));
        let job = self.job(target, settings, work);
        // A target whose `MACH_O_TYPE` is `staticlib` answers its bundle's
        // binary with an archive, not a dylib: CocoaPods' umbrella
        // frameworks spell it so, and Xcode runs the librarian over their
        // objects, not the dynamic linker - which is how a target whose only
        // source is a dummy, and so has no entry point at all, links clean.
        let archive = settings
            .get("MACH_O_TYPE")
            .is_some_and(|kind| kind == "staticlib");
        if package == PackageType::Bundle {
            // A resource bundle carries no code; one that compiled some is a
            // loadable bundle, which iOS does not load.
            if !objects.is_empty() {
                self.warn(format!(
                    "{product} is a bundle with code: iOS loads no bundle's code, so its sources are not linked"
                ));
            }
        } else if archive {
            job.archive(&objects, &binary)?;
        } else if swift.is_empty() {
            job.link_c(&objects, &links, &binary, install_name.as_deref())?;
        } else {
            job.link_swift(&objects, &links, &binary, install_name.as_deref())?;
        }
        // The link writes its debug bundle beside the binary. Xcode keeps the
        // dSYM beside the product, named for it and outside the bundle, so
        // what ships carries no debug information.
        let dsym = dir.join(format!("{executable}.dSYM"));
        if dsym.is_dir() {
            let moved = products.join(format!("{file_name}.dSYM"));
            let _ = std::fs::remove_dir_all(&moved);
            std::fs::rename(&dsym, &moved)?;
        }

        // Xcode's "Extract App Intents Metadata" step, after the link: the
        // bundle's intents, entities and App Shortcuts, which the system
        // registers at install. A source the metadata cannot describe yet
        // leaves the bundle without it - the app runs, and the system does
        // not learn of its intents.
        const_values.retain(|values| values.is_file());
        if !const_values.is_empty() {
            let tools = platform_version(&self.sdk.sdk).unwrap_or_else(|| "xtool".to_owned());
            match crate::appintents::write_metadata(&const_values, &dir, &tools) {
                Ok(crate::appintents::Outcome::Written) => {
                    tracing::info!("wrote App Intents metadata for {product}")
                }
                Ok(crate::appintents::Outcome::Nothing) => {}
                Err(e) => tracing::warn!(
                    "{product} carries no App Intents metadata, so the system will not list its intents: {e}"
                ),
            }
        }

        // A package product built as a dynamic library rides in the app,
        // where the link's `@executable_path/Frameworks` rpath finds it,
        // and an extension's `@executable_path/../../Frameworks` finds the
        // app's. Xcode embeds them in the app alone: VLC's resource bundles
        // and extensions each carried a copy of VLCKit, 300 MB in all.
        if package == PackageType::App {
            self.embed_dylibs(&dir)?;
        }
        let plist = self.bundle_plist(settings, work, package)?;
        write_plist(&dir.join("Info.plist"), plist)?;

        // Xcode's App Intents training step, after the extraction: the
        // phrase models Siri and Spotlight recognise the bundle's App
        // Shortcuts by, named for the app its Info.plist names.
        if intents {
            match crate::appintents::write_shortcut_models(&dir) {
                Ok(warnings) => {
                    for warning in warnings {
                        tracing::warn!("{product}: {warning}");
                    }
                }
                Err(e) => tracing::warn!(
                    "{product} carries no App Shortcuts phrase models, so Siri will not recognise its shortcut phrases: {e}"
                ),
            }
        }

        // Signing reads the entitlements from the bundle, under the name Xcode
        // uses. Xcode expands the build settings the file names - an app
        // group spelled `$(PRODUCT_APP_GROUP_IDENTIFIER)` - as it does an
        // Info.plist's.
        if let Some(entitlements) = target_entitlements(settings)? {
            write_plist(
                &dir.join(format!("{executable}.entitlements")),
                entitlements,
            )?;
        }

        let bundle_id = match package {
            // A resource bundle need not name itself.
            PackageType::Bundle => settings
                .get("PRODUCT_BUNDLE_IDENTIFIER")
                .map(|id| id.to_string())
                .unwrap_or_default(),
            _ => app_defaults(settings)?.bundle_id,
        };
        let app = AppBundle {
            dir,
            name: product,
            bundle_id,
        };
        Ok(match package {
            PackageType::App => Product::App(app),
            PackageType::Extension | PackageType::Framework | PackageType::Bundle => {
                Product::Path(app.dir)
            }
        })
    }

    /// Compile and archive a static library. A library's scripts run first:
    /// the product of a target with no sources is a file an external build
    /// system produced and a script links into place.
    fn library(&mut self, target: &Target, settings: &Settings, work: &Path) -> Result<Product> {
        let layout = Layout::outside_bundle();
        // Xcode runs a target's phases in the order the project declares
        // them. CocoaPods places "Copy generated compatibility header"
        // after the sources: the script copies the header the Swift compile
        // wrote, and the pod's module map - which the script writes beside
        // it, for the pod's consumers to read - names the copy, so the
        // header must exist by the time the script runs. A script declared
        // before the sources, a pod's resource bundle, runs before they
        // compile, as the declaration says.
        let phases = target.phases();
        let sources = phases
            .iter()
            .position(|phase| matches!(phase, Phase::Sources { .. }))
            .unwrap_or(usize::MAX);
        let mut late = Vec::new();
        for (index, phase) in phases.iter().enumerate() {
            if let Some(script) = ScriptPhase::of(phase) {
                match index < sources {
                    true => self.run_script_phase(&script, settings, &layout, work)?,
                    false => late.push(script),
                }
            }
        }

        // Swift compiles before the Objective-C sources read its interface
        // header, the way Xcode orders a mixed target.
        let swift = self.swift_sources(target, settings, work)?;
        let file = target
            .product_file_name()
            .unwrap_or_else(|| format!("lib{}.a", settings.product_name()));
        let products = settings
            .built_products()
            .map(PathBuf::from)
            .unwrap_or_else(|| self.products.clone());
        let out = products.join(&file);
        let mut objects = Vec::new();
        if !swift.is_empty() {
            let job = self.job(target, settings, work);
            // Xcode's static library hands its Swift interface to the targets
            // that link it: `<Module>.swiftmodule` rests beside the archive,
            // the flat layout the library's own directory carries, and a
            // consumer's `import Module` reads it from there.
            let module = products.join(format!("{}.swiftmodule", job.swift_module()));
            let compiled = job.compile_swift(
                &swift,
                &module_name(&settings.product_name()),
                Some(&module),
                false,
            )?;
            objects.extend(compiled.objects);
        }
        let mut batch = Vec::new();
        for source in target.sources(settings) {
            match source.kind {
                // Swift, and the Swift an intent definition generated,
                // compiled before the sources ran.
                FileType::Swift | FileType::IntentDefinition => {}
                // The compiler's own answer: a library links no metallib,
                // and a source this host cannot compile stops the build.
                FileType::Metal => {
                    let air = work.join(object_name(&source.path).replace(".o", ".air"));
                    self.spawn_tool(
                        "metal",
                        &[
                            "-target".to_owned(),
                            triple("air64", &settings.deployment_target()),
                            "-c".to_owned(),
                            source.path.display().to_string(),
                            "-o".to_owned(),
                            air.display().to_string(),
                        ],
                    )?;
                }
                _ => self.compile_source(target, source, settings, work, &mut batch)?,
            }
        }
        objects.extend(self.job(target, settings, work).compile_all(batch)?);

        // A script the project placed after the sources - CocoaPods'
        // compatibility-header copy - runs on the header the compile wrote.
        for script in &late {
            self.run_script_phase(script, settings, &layout, work)?;
        }

        if objects.is_empty() {
            return Ok(match out.is_file() {
                true => Product::Path(out),
                false => {
                    self.warn(format!("{} produces no {}", target.name(), file));
                    Product::Nothing
                }
            });
        }
        let job = self.job(target, settings, work);
        job.archive(&objects, &out)?;
        Ok(Product::Path(out))
    }

    /// Run the external tool a legacy target names, in the directory it names.
    fn run_tool(&mut self, target: &Target, settings: &Settings, work: &Path) -> Result<Product> {
        // A legacy target whose build tool resolves to nothing builds no
        // product: its consumers link nothing and consume no output, so
        // the build stops naming the target.
        let Some(tool) = target.build_tool(settings) else {
            return Err(Error::msg(format!("{} names no build tool", target.name())));
        };
        if !tool.program.is_file() {
            return Err(Error::msg(format!(
                "{} builds with {}, which does not exist",
                target.name(),
                tool.program.display()
            )));
        }
        std::fs::create_dir_all(&tool.working_directory)?;
        let mut cmd = Command::new(&tool.program);
        cmd.args(&tool.arguments)
            .current_dir(&tool.working_directory)
            .envs(self.script_env(
                settings,
                &Layout::outside_bundle(),
                work,
                tool.pass_settings_in_environment,
            ));
        println!(
            "running {} {}",
            tool.program.display(),
            tool.arguments.join(" ")
        );
        run(&mut cmd, &tool.program.display().to_string())?;
        Ok(Product::Nothing)
    }

    /// Run an aggregate target's script phases: its product is what they write.
    fn run_scripts(
        &mut self,
        target: &Target,
        settings: &Settings,
        work: &Path,
    ) -> Result<Product> {
        for phase in target.phases() {
            if let Some(script) = ScriptPhase::of(&phase) {
                self.run_script_phase(&script, settings, &Layout::outside_bundle(), work)?;
            }
        }
        Ok(Product::Nothing)
    }

    /// The Swift a target's sources build: its own files, and the code its
    /// intent definitions declare. Xcode runs `intentbuilderc` to write that
    /// code, a tool of the macOS toolchain a Linux build has no copy of, so
    /// the classes are generated from the definition here.
    fn swift_sources(
        &self,
        target: &Target,
        settings: &Settings,
        work: &Path,
    ) -> Result<Vec<PathBuf>> {
        let mut swift = Vec::new();
        for source in target.sources(settings) {
            match source.kind {
                FileType::Swift => swift.push(source.path),
                FileType::IntentDefinition => {
                    swift.push(self.generate_intents(&source.path, work)?)
                }
                _ => {}
            }
        }
        // The app's code names an image by a member, `UIImage.albumTilt`;
        // the catalog's folders spell it, and Xcode's generated file hands
        // the module the members.
        if settings.flag(
            "ASSETCATALOG_COMPILER_GENERATE_SWIFT_ASSET_SYMBOL_EXTENSIONS",
            false,
        ) {
            if let Some(path) = self.asset_symbols(target, settings, work)? {
                swift.push(path);
            }
        }
        if crate::ld64::needs_ld64(&self.arch) && !swift.is_empty() {
            return Err(Error::msg(format!(
                "{} has Swift sources, and Swift does not build for {}: its runtime needs \
                 iOS 12 on arm64. A target for these devices is C and Objective-C",
                target.name(),
                self.arch
            )));
        }
        Ok(swift)
    }

    /// Write Xcode's `GeneratedAssetSymbols.swift`: one static member per
    /// image of the target's catalogs. The naming, the namespaces and the
    /// accessors' bundle are actool's, shared with the tool's own
    /// `--generate-swift-asset-symbols` answer.
    fn asset_symbols(
        &self,
        target: &Target,
        settings: &Settings,
        work: &Path,
    ) -> Result<Option<PathBuf>> {
        let catalogs: Vec<PathBuf> = target
            .resources(settings)
            .into_iter()
            .filter(|resource| resource.kind == FileType::AssetCatalog)
            .map(|resource| resource.path)
            .collect();
        if catalogs.is_empty() {
            return Ok(None);
        }
        // A target that deploys before iOS 17 takes Xcode's backwards
        // deployment support, unless its settings turn it off.
        let backwards = match settings
            .get("ASSETCATALOG_COMPILER_GENERATE_ASSET_SYMBOL_BACKWARDS_DEPLOYMENT_SUPPORT")
            .as_deref()
        {
            Some("YES") => true,
            Some("NO") => false,
            _ => crate::actool::needs_backwards_symbols(&settings.deployment_target()),
        };
        let text = crate::actool::swift_asset_symbols(&catalogs, "main", backwards);
        let path = work.join("DerivedSources/GeneratedAssetSymbols.swift");
        std::fs::create_dir_all(
            path.parent()
                .ok_or_else(|| Error::msg("the generated symbols have no directory"))?,
        )?;
        buildcache::write_if_changed(&path, text.as_bytes())?;
        Ok(Some(path))
    }

    /// Write the Swift of one intent definition, and name the file it went to.
    fn generate_intents(&self, path: &Path, work: &Path) -> Result<PathBuf> {
        let dir = work.join("Generated");
        std::fs::create_dir_all(&dir)?;
        // swiftc reads a source by its `.swift` suffix: a stem without it is
        // an "unexpected input file".
        let mut name = path.file_stem().unwrap_or_default().to_os_string();
        name.push(".swift");
        let file = dir.join(name);
        buildcache::write_if_changed(&file, intents::generate(&std::fs::read(path)?)?.as_bytes())?;
        Ok(file)
    }

    /// Add one source of a sources phase to the compiles `batch` runs. A
    /// file a build rule claims is not compiled at all: the rule is how a
    /// project turns a Mach interface definition into the C file the phases
    /// compile and the headers they read, and it runs here, before any of
    /// the batch's compiles reads what it wrote.
    fn compile_source(
        &mut self,
        target: &Target,
        source: Source,
        settings: &Settings,
        work: &Path,
        batch: &mut Vec<Source>,
    ) -> Result<()> {
        match target.rule_for(source.kind) {
            Some(rule) => self.run_rule(&source, &rule, settings, work, batch),
            None => {
                batch.push(source);
                Ok(())
            }
        }
    }

    /// Run the rule that builds one source, and add what it wrote to the
    /// compiles `batch` runs.
    ///
    /// Xcode gives a rule its own `DERIVED_FILE_DIR` and finds the headers it
    /// writes through the build's headermap; the directory below is both jobs,
    /// named by a path a compile is told to search.
    fn run_rule(
        &mut self,
        source: &Source,
        rule: &Rule,
        settings: &Settings,
        work: &Path,
        batch: &mut Vec<Source>,
    ) -> Result<()> {
        // A source whose rule names a compiler this build does not carry
        // cannot be built, and a source that is not compiled is a symbol the
        // product will not have. The build stops, naming the rule.
        if rule.compiler_spec() != "com.apple.compilers.proxy.script" {
            return Err(Error::msg(format!(
                "{} is built by {}, which this build does not run: {}",
                source.kind.pbx_name(),
                rule.compiler_spec(),
                source.path.display()
            )));
        }
        let dir = work.join("Generated");
        std::fs::create_dir_all(&dir)?;
        let derived = dir.display().to_string();
        let outputs: Vec<String> = rule
            .output_files()
            .iter()
            .map(|output| output.replace("$(DERIVED_FILE_DIR)", &derived))
            .collect();
        let name = format!("rule {}", source.path.display());
        // A rule runs for a source whose outputs are missing, or that
        // changed since the rule last ran.
        let deps = ScriptDeps {
            inputs: vec![source.path.clone()],
            outputs: outputs.iter().map(PathBuf::from).collect(),
        };
        self.run_script(
            &name,
            rule.script(),
            settings,
            &Layout::outside_bundle(),
            work,
            &rule_env(&source.path, &dir, &outputs),
            Some(&deps),
        )?;

        for output in outputs.into_iter().map(PathBuf::from) {
            let kind = pbxproj::file_type_of(&output);
            if kind.is_compilable() {
                batch.push(Source {
                    path: output,
                    kind,
                    compiler_flags: Vec::new(),
                });
            }
        }
        Ok(())
    }

    /// Run one script phase: the project's own shell code, under the build's
    /// environment, in the project's directory.
    /// `extra` is what only this script reads: a build rule is told which file
    /// it was matched for and which outputs it promises.
    /// Run one of a target's script phases as Xcode runs it: with the
    /// files it names in its environment, spelled as its script sees them,
    /// and when Xcode's dependency analysis says it has to.
    fn run_script_phase(
        &mut self,
        phase: &ScriptPhase,
        settings: &Settings,
        layout: &Layout,
        work: &Path,
    ) -> Result<()> {
        // Xcode hands a script phase the files its phase names, expanded and
        // numbered, and CocoaPods' scripts read them by name - the RTCCore
        // pod's prebuild check is one. A name the script's own environment
        // carries - `$(UNLOCALIZED_RESOURCES_FOLDER_PATH)` - is spelled the
        // way the script reads it.
        let derived = work.join("Generated");
        let known = self.script_env(settings, layout, work, false);
        let extra = script_phase_env(
            settings,
            &derived,
            phase.input_files,
            phase.output_files,
            &known,
        );
        // Those files are also the phase's dependencies: a phase that names
        // outputs, and is not marked to run on every build, runs when one is
        // missing or what it read changed.
        let deps =
            (!phase.always_out_of_date).then(|| ScriptDeps::from_env(&extra, settings.src_root()));
        self.run_script(
            phase.name,
            phase.script,
            settings,
            layout,
            work,
            &extra,
            deps.as_ref(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn run_script(
        &mut self,
        name: &str,
        script: &str,
        settings: &Settings,
        layout: &Layout,
        work: &Path,
        extra: &[(String, String)],
        deps: Option<&ScriptDeps>,
    ) -> Result<()> {
        self.scripts += 1;
        let dir = work.join("Scripts");
        std::fs::create_dir_all(&dir)?;
        let file = dir.join(format!("{}-{}.sh", self.scripts, module_name(name)));
        let mut env = self.script_env(settings, layout, work, true);
        env.extend(extra.iter().cloned());
        let text = case_paths(
            &host_tool_paths(script, &self.bin),
            settings.src_root(),
            &env,
        );
        buildcache::write_if_changed(&file, text.as_bytes())
            .map_err(|e| Error::msg(format!("cannot write {}: {e}", file.display())))?;
        // The script runs in the project's own source root, so its file
        // is named by an absolute path: the shell resolves it from that
        // directory, not from the build's.
        let file = std::path::absolute(&file)
            .map_err(|e| Error::msg(format!("cannot name {}: {e}", file.display())))?;
        // Xcode creates the script's `DERIVED_FILE_DIR` before it runs, and
        // CocoaPods' Check prebuild copies its checksum there.
        std::fs::create_dir_all(work.join("Generated"))?;
        let mut cmd = Command::new("/bin/sh");
        cmd.arg(&file).current_dir(settings.src_root()).envs(env);
        // The scripts the phase runs in turn are the project's files, which
        // call Xcode's tools at macOS's paths: they run where those paths
        // answer.
        let paths = self.mac_paths.get_or_insert_with(|| {
            let paths =
                crate::macpaths::MacPaths::prepare(&self.bin, &self.work.join("MacOSUsr"));
            if paths.is_none() {
                tracing::warn!(
                    "script phases run without macOS's tool paths: this host cannot overlay /usr for them, so a script that calls /usr/libexec/PlistBuddy or /usr/bin/xcrun by path will not find it"
                );
            }
            paths
        });
        if let Some(paths) = paths {
            paths.apply(&mut cmd)?;
        }
        // Xcode's dependency analysis: a phase that names no outputs runs
        // on every build, as Xcode warns it will; one that names them runs
        // when an output is missing, or the script, its environment or an
        // input it names changed since it last ran.
        let deps = deps.filter(|deps| !deps.outputs.is_empty());
        let signature = buildcache::signature(&cmd, &[&text]);
        if let Some(deps) = deps {
            let outputs: Vec<&Path> = deps.outputs.iter().map(PathBuf::as_path).collect();
            if self.cache.borrow_mut().is_fresh(&signature, &outputs) {
                tracing::debug!("script phase `{name}` is up to date");
                return Ok(());
            }
            self.cache.borrow_mut().forget(&deps.outputs[0]);
        }
        tracing::info!("running script phase `{name}`");
        // A script's failure is the build's. A script that runs a tool this
        // host does not carry - the shell's 126, the shell's 127 - names a
        // tool the build cannot run, and the build stops: a resource the
        // script was to produce is a resource the bundle will not have, and
        // shipping it missing is not an answer.
        run(&mut cmd, &format!("script `{name}`"))?;
        if let Some(deps) = deps {
            self.cache.borrow_mut().record(
                &deps.outputs[0],
                signature,
                deps.inputs.iter().cloned(),
            );
        }
        Ok(())
    }

    /// The environment a script runs under: the settings table, the directories
    /// a build names, and a toolchain on `PATH` behind an `xcrun` shim.
    fn script_env(
        &self,
        settings: &Settings,
        layout: &Layout,
        work: &Path,
        with_settings: bool,
    ) -> BTreeMap<String, String> {
        let mut env = self.script_env_without_folders(settings, layout, work, with_settings);
        env.extend(layout.folders());
        env
    }

    fn script_env_without_folders(
        &self,
        settings: &Settings,
        layout: &Layout,
        work: &Path,
        with_settings: bool,
    ) -> BTreeMap<String, String> {
        let mut env = match with_settings {
            true => settings.environment(),
            false => BTreeMap::new(),
        };
        let build_dir = self.products.parent().unwrap_or(&self.products);
        let work_dir = work.to_string_lossy().into_owned();
        let mut path = format!(
            "{}:{}",
            self.bin.display(),
            self.tools.toolchain_bin.display()
        );
        if let Some(existing) = std::env::var_os("PATH") {
            path.push(':');
            path.push_str(&existing.to_string_lossy());
        }
        let cflags = format!(
            "-target {} -isysroot {}",
            self.triple,
            self.sdk.sdk.display()
        );
        let mut ldflags = cflags.clone();
        for dir in &self.sdk.libraries {
            ldflags.push_str(&format!(" -L{}", dir.display()));
        }
        ldflags.push_str(&format!(" -L{}", self.products.display()));
        for (key, value) in [
            ("PATH".to_owned(), path),
            ("ACTION".to_owned(), "build".to_owned()),
            ("CURRENT_ARCH".to_owned(), self.arch.clone()),
            ("NATIVE_ARCH".to_owned(), self.arch.clone()),
            (
                "CONTENTS_FOLDER_PATH".to_owned(),
                layout.contents_folder.clone(),
            ),
            (
                "FULL_PRODUCT_NAME".to_owned(),
                layout.full_product_name.clone(),
            ),
            ("EXECUTABLE_PATH".to_owned(), layout.executable_path.clone()),
            (
                "PRODUCT_SETTINGS_PATH".to_owned(),
                layout.product_settings_path.clone(),
            ),
            ("TEMP_DIR".to_owned(), work_dir.clone()),
            ("TARGET_TEMP_DIR".to_owned(), work_dir.clone()),
            (
                "DERIVED_SOURCES_DIR".to_owned(),
                format!("{work_dir}/DerivedSources"),
            ),
            ("CONFIGURATION_TEMP_DIR".to_owned(), work_dir),
            (
                "OBJROOT".to_owned(),
                build_dir.to_string_lossy().into_owned(),
            ),
            (
                "SYMROOT".to_owned(),
                build_dir.to_string_lossy().into_owned(),
            ),
            (
                "BUILD_DIR".to_owned(),
                build_dir.to_string_lossy().into_owned(),
            ),
            (
                "PRODUCTS_FOLDER".to_owned(),
                self.products.to_string_lossy().into_owned(),
            ),
            // Xcode derives `BUILT_PRODUCTS_DIR`, and the `TARGET_BUILD_DIR`
            // scripts write to, from `CONFIGURATION_BUILD_DIR` when a build
            // setting names it. A CocoaPods target's script phase copies the
            // pod's module map and generated header into
            // `${BUILT_PRODUCTS_DIR}`, and the pod's consumers read the map
            // from `${CONFIGURATION_BUILD_DIR}` - the two must answer the
            // same directory, and the build's products root answers no pod's.
            (
                "BUILT_PRODUCTS_DIR".to_owned(),
                settings
                    .get("CONFIGURATION_BUILD_DIR")
                    .unwrap_or_else(|| self.products.to_string_lossy().into_owned()),
            ),
            (
                "TARGET_BUILD_DIR".to_owned(),
                settings
                    .get("CONFIGURATION_BUILD_DIR")
                    .unwrap_or_else(|| self.products.to_string_lossy().into_owned()),
            ),
            (
                "DEVELOPER_DIR".to_owned(),
                self.developer.to_string_lossy().into_owned(),
            ),
            (
                "CC".to_owned(),
                self.bin.join("clang").to_string_lossy().into_owned(),
            ),
            (
                "CXX".to_owned(),
                self.bin.join("clang++").to_string_lossy().into_owned(),
            ),
            ("CFLAGS".to_owned(), cflags.clone()),
            ("CPPFLAGS".to_owned(), cflags),
            ("LDFLAGS".to_owned(), ldflags),
            ("HOSTCC".to_owned(), "cc".to_owned()),
            // A CMake a script configures cross-compiles for this build's
            // device, the way a macOS host's CMake builds it natively. The
            // script that isolates its host-tool build with `env -i` drops
            // this name, and the clang shim answers it for the machine.
            (
                "CMAKE_TOOLCHAIN_FILE".to_owned(),
                self.bin
                    .join("ios.toolchain.cmake")
                    .to_string_lossy()
                    .into_owned(),
            ),
            (
                "SWIFT_EXEC".to_owned(),
                self.tools.swiftc.to_string_lossy().into_owned(),
            ),
        ] {
            env.insert(key, value);
        }
        // A script's tool that loads the toolchain's sourcekit - SwiftLint
        // among them - asks for this name first. The host carries no
        // swiftenv, the toolchain's libraries sit beside the driver rather
        // than in /usr/lib, and the `swift` a script runs is this build's
        // shim, so the library's own name is the one answer that holds.
        if let Some(usr) = self.tools.toolchain_bin.parent() {
            env.insert(
                "LINUX_SOURCEKIT_LIB_PATH".to_owned(),
                usr.join("lib").to_string_lossy().into_owned(),
            );
        }
        env
    }

    /// The `PATH` prefix a script sees. `xcrun` answers for the toolchain to
    /// scripts written against Xcode, and the `clang` wrapper supplies the
    /// target and SDK a meson cross file spells as plain `clang`.
    fn write_shims(&self) -> Result<()> {
        std::fs::create_dir_all(&self.bin)?;
        let xcrun = xcrun_shim(
            &self.sdk.sdk,
            &self.sdk_version,
            &self.tools.toolchain_bin,
            &self.bin,
        );
        write_script(&self.bin.join("xcrun"), &xcrun)?;
        // A script's `swift` runs the host compiles of a SwiftPM package's
        // manifest and plugin tools, and this build's SDKROOT, handed to
        // the driver, is a sysroot they die on. The driver answers for the
        // host without it; see `swift_shim`.
        write_script(
            &self.bin.join("swift"),
            &swift_shim(&self.tools.toolchain_bin),
        )?;
        // genstrings scans code for NSLocalizedString keys and writes them
        // to a strings file. A project's script phase runs it to refresh the
        // strings file the repo keeps, and xtool carries the scan: the shim
        // runs this build's own, so the keys come from the project's sources.
        if let Some(exe) = self
            .tool_program
            .clone()
            .or_else(|| std::env::current_exe().ok())
        {
            let exe = quote(&exe);
            let script = format!("#!/bin/sh\nexec {exe} __genstrings \"$@\"\n", exe = exe);
            write_script(&self.bin.join("genstrings"), &script)?;
        }

        // A build tool that runs a plain `clang` gets this build's compiler:
        // the triple, the SDK and the linker. The bundle's macOS SDK is the
        // name a script's own `xcrun --sdk macosx` answers, and the ask the
        // shim reads to compile for the machine; see `clang_shim`.
        let mac_sdk = self
            .sdk
            .bundle
            .join("Developer/Platforms/MacOSX.platform/Developer/SDKs/MacOSX.sdk");
        let mac_sdk = mac_sdk.is_dir().then_some(mac_sdk);
        for name in ["clang", "clang++"] {
            let script = clang_shim(
                &self.tools.toolchain_bin.join(name),
                &self.triple,
                &self.sdk.sdk,
                self.sdk.linker.as_deref(),
                mac_sdk.as_deref(),
            );
            write_script(&self.bin.join(name), &script)?;
        }
        // A CMake a script configures builds for this build's device, the
        // way a macOS host's CMake builds it natively; see `cmake_toolchain`.
        let toolchain = cmake_toolchain(
            &self.arch,
            &self.sdk.sdk,
            &self.bin.join("clang"),
            &self.bin.join("clang++"),
        );
        buildcache::write_if_changed(&self.bin.join("ios.toolchain.cmake"), toolchain.as_bytes())
            .map_err(|e| Error::msg(format!("cannot write the CMake toolchain: {e}")))?;
        // The archiver and index builder under the names a cross file uses.
        for (name, real) in [("ar", "llvm-ar"), ("ranlib", "llvm-ranlib")] {
            let tool = self.tools.toolchain_bin.join(real);
            if !tool.is_file() {
                continue;
            }
            let real = quote(&tool);
            let script = format!("#!/bin/sh\nexec {real} \"$@\"\n", real = real);
            write_script(&self.bin.join(name), &script)?;
        }
        // The Mach Interface Generator is a tool of the macOS toolchain, and a
        // project's `.defs` build rule runs it by name. xtool generates the
        // same stubs itself, so the rule finds a `mig`.
        if let Some(exe) = self
            .tool_program
            .clone()
            .or_else(|| std::env::current_exe().ok())
        {
            let exe = quote(&exe);
            let script = format!("#!/bin/sh\nexec {exe} mig \"$@\"\n", exe = exe);
            write_script(&self.bin.join("mig"), &script)?;
            // The build's own tools stand on a script phase's PATH as
            // well: a script that runs actool, metal, metallib,
            // xcstringstool or xcodebuild by name runs this build's tools.
            for tool in resourcetools::TOOLS
                .iter()
                .chain(std::iter::once(&"xcodebuild"))
                .chain(["xcode-select", "sw_vers", "plistbuddy"].iter())
            {
                let script = format!("#!/bin/sh\nexec {exe} {tool} \"$@\"\n", exe = exe);
                write_script(&self.bin.join(tool), &script)?;
            }
            // The tool's own name is the spelling a script carries: the
            // build-number phase writes `/usr/libexec/PlistBuddy`, and the
            // rewrite of that path below finds this name in the shim
            // directory.
            write_script(
                &self.bin.join("PlistBuddy"),
                &format!("#!/bin/sh\nexec {exe} plistbuddy \"$@\"\n", exe = exe),
            )?;
        }
        // CocoaPods' script phases copy a pod's generated compatibility
        // header, its module map and its umbrella header with `ditto`, and the
        // copies put the pod's module where a dependent's `import Pod` reads
        // it. Linux carries no ditto: `cp` answers a file, and `-R` a
        // directory, which is all the copies ask for.
        let ditto = r#"#!/bin/sh
# xtool's ditto. The copies a script phase makes of a header, a module map,
# an umbrella header with ditto; Linux carries none, so `cp` answers a file,
# and `-R` a directory.
while [ $# -gt 1 ]; do
  case "$1" in
    -*) shift;;
    *) break;;
  esac
done
[ $# -eq 2 ] || { echo "ditto: need a source and a destination" >&2; exit 2; }
mkdir -p "$(dirname "$2")"
if [ -d "$1" ]; then
  cp -R "${1%/}" "$2"
else
  cp "$1" "$2"
fi
"#;
        write_script(&self.bin.join("ditto"), ditto)?;
        Ok(())
    }

    /// The resources phase: files copied into the bundle. An asset catalog
    /// is compiled by actool into the bundle's `Assets.car`, and the app icon
    /// the build names keys its `CFBundleIcons`; a storyboard and a xib are
    /// compiled by ibtool into the bundle's `.storyboardc` and `.nib`.
    fn copy_resources(
        &mut self,
        target: &Target,
        settings: &Settings,
        dir: &Path,
        work: &Path,
    ) -> Result<()> {
        let mut catalogs: Vec<PathBuf> = Vec::new();
        // The target's own Info.plist is processed into the bundle, never
        // copied: Xcode warns of one in the resources phase and leaves it out.
        let info_plist = settings.info_plist();
        for resource in target.resources(settings) {
            if info_plist.as_ref() == Some(&resource.path) {
                continue;
            }
            match resource.kind {
                FileType::AssetCatalog => catalogs.push(resource.path.clone()),
                // An Icon Composer icon is actool's input as a catalog is,
                // never a folder copied into the bundle.
                FileType::IconComposer if resource.path.is_dir() => {
                    catalogs.push(resource.path.clone())
                }
                // An interface is compiled by ibtool: a xib becomes a
                // `.nib`, a storyboard a `.storyboardc`, inside the bundle
                // and its locale directory.
                FileType::Other if is_storyboard(&resource.path) => {
                    self.compile_interface(&resource, settings, dir, work)?;
                }
                // A product reference is a build's output, not an input.
                FileType::Product => {}
                _ => {
                    // A missing resource is a missing build input: Xcode
                    // fails the build ("Build input file cannot be
                    // found"), and an app that ships without the file
                    // crashes reading it at runtime. The build stops,
                    // naming the file.
                    if !resource.path.exists() {
                        return Err(Error::msg(format!(
                            "resource not found: {}",
                            resource.path.display()
                        )));
                    }
                    // A variant group's file lands in the bundle's locale
                    // directory, under the resource's name.
                    let dir = match &resource.locale {
                        Some(locale) => {
                            let dir = dir.join(format!("{locale}.lproj"));
                            std::fs::create_dir_all(&dir)?;
                            dir
                        }
                        None => dir.to_path_buf(),
                    };
                    copy_into(&resource.path, &dir)?;
                }
            }
        }
        // Every catalog of the target compiles into one car.
        if !catalogs.is_empty() {
            self.compile_catalogs(&catalogs, dir, work, settings)?;
        }
        Ok(())
    }

    /// Compile one interface with ibtool: the flags are the ones Apple's
    /// iOS compiles carry - the module the target's product names, the
    /// platform, the deployment target, the device families - and the keys
    /// the partial plist it leaves behind join the bundle. A xib compiles
    /// to `<name>.nib`, a storyboard to `<name>.storyboardc`, inside the
    /// bundle's locale directory when the resource carries one.
    fn compile_interface(
        &mut self,
        resource: &Resource,
        settings: &Settings,
        dir: &Path,
        work: &Path,
    ) -> Result<()> {
        // An interface the build cannot find is a missing build input:
        // the bundle ships no nib for it, so the build stops.
        if !resource.path.exists() {
            return Err(Error::msg(format!(
                "resource not found: {}",
                resource.path.display()
            )));
        }
        let dir = match &resource.locale {
            Some(locale) => {
                let dir = dir.join(format!("{locale}.lproj"));
                std::fs::create_dir_all(&dir)?;
                dir
            }
            None => dir.to_path_buf(),
        };
        let stem = resource
            .path
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let module = module_name(
            &settings
                .get("PRODUCT_MODULE_NAME")
                .unwrap_or_else(|| settings.product_name()),
        );
        let mut args: Vec<String> = vec![
            "--errors".to_owned(),
            "--warnings".to_owned(),
            "--notices".to_owned(),
            "--platform".to_owned(),
            settings
                .get("SDKROOT")
                .map(|s| s.to_string())
                .unwrap_or_else(|| "iphoneos".to_owned()),
            "--module".to_owned(),
            module,
            "--auto-activate-custom-fonts".to_owned(),
            "--minimum-deployment-target".to_owned(),
            settings.deployment_target(),
        ];
        let families = settings
            .get("TARGETED_DEVICE_FAMILY")
            .unwrap_or_else(|| "1,2".to_owned());
        for device in target_devices(&families) {
            args.extend(["--target-device".to_owned(), device]);
        }
        let partial = work.join(format!("{stem}-PartialInfo.plist"));
        args.extend([
            "--output-partial-info-plist".to_owned(),
            partial.display().to_string(),
        ]);
        let output = if resource.path.extension().is_some_and(|e| e == "storyboard") {
            args.extend([
                "--compilation-directory".to_owned(),
                dir.display().to_string(),
            ]);
            dir.join(format!("{stem}.storyboardc"))
        } else {
            let nib = dir.join(format!("{stem}.nib"));
            args.extend(["--compile".to_owned(), nib.display().to_string()]);
            nib
        };
        args.push(resource.path.display().to_string());
        self.spawn_tool_cached(
            "ibtool",
            &args,
            vec![resource.path.clone()],
            &[&output, &partial],
        )?;
        // The keys the compile leaves join the bundle's plist. An iOS
        // interface adds none - the measured partial is the empty dict -
        // and a tool that names keys has them merged.
        let keys = self.interface_keys.entry(work.to_path_buf()).or_default();
        for (key, value) in read_plist_file(&partial)? {
            keys.insert(key, value);
        }
        Ok(())
    }

    /// Compile the target's asset catalogs into the bundle's `Assets.car`:
    /// actool runs as the frontend it is, with the flags Xcode hands it, and
    /// the partial Info.plist it writes names the app icon. The keys are the
    /// tool's, not a handler's, and the same answer reaches a person who
    /// runs `xtool actool` from a shell.
    fn compile_catalogs(
        &mut self,
        inputs: &[PathBuf],
        dir: &Path,
        work: &Path,
        settings: &Settings,
    ) -> Result<()> {
        // A catalog the build cannot find is a missing build input.
        for input in inputs {
            if !input.is_dir() {
                return Err(Error::msg(format!(
                    "resource not found: {}",
                    input.display()
                )));
            }
        }
        let platform = settings
            .get("SDKROOT")
            .map(|s| s.to_string())
            .unwrap_or_else(|| "iphoneos".to_owned());
        let min_os = app_defaults(settings)?.min_os;
        let mut args: Vec<String> = vec![
            "--compile".to_owned(),
            dir.join("Assets.car").display().to_string(),
            "--platform".to_owned(),
            platform,
            "--minimum-deployment-target".to_owned(),
            min_os,
        ];
        let icon = settings
            .get("ASSETCATALOG_COMPILER_APPICON_NAME")
            .map(|s| s.to_string())
            .filter(|name| !name.is_empty());
        if let Some(name) = &icon {
            args.extend(["--app-icon".to_owned(), name.clone()]);
        }
        // The icons a person can switch the app to, which actool keys as the
        // bundle's alternate icons.
        for name in settings.list("ASSETCATALOG_COMPILER_ALTERNATE_APPICON_NAMES") {
            args.extend(["--alternate-app-icon".to_owned(), name]);
        }
        if settings.flag("ASSETCATALOG_COMPILER_INCLUDE_ALL_APPICON_ASSETS", false) {
            args.push("--include-all-app-icons".to_owned());
        }
        let partial = work.join("actool-info.plist");
        args.extend([
            "--output-partial-info-plist".to_owned(),
            partial.display().to_string(),
        ]);
        args.extend(inputs.iter().map(|p| p.display().to_string()));
        // A catalog is a tree: an image added, removed or edited anywhere in
        // it compiles the catalog again.
        let files = inputs
            .iter()
            .flat_map(|catalog| buildcache::tree(catalog))
            .collect();
        // An Icon Composer icon alone writes a store too: Xcode 26 compiles
        // its layers into one, beside the files it is drawn into.
        let car = dir.join("Assets.car");
        let outputs: Vec<&Path> = vec![&car, &partial];
        self.spawn_tool_cached("actool", &args, files, &outputs)?;
        // The partial plist carries the icon keys of the icons the build
        // names, and none when it names none.
        self.asset_keys
            .insert(work.to_path_buf(), read_plist_file(&partial)?);
        Ok(())
    }

    /// A CopyFiles phase: files copied to a folder inside the bundle, which is
    /// how an app extension lands in `PlugIns`.
    fn copy_files(&mut self, target: &Target, settings: &Settings, dir: &Path) -> Result<()> {
        for (file, directory, headerless) in target.copied_files(settings) {
            // A copied product no dependency builds, the extension an app
            // copies into its bundle, is built first: a copy phase reads what
            // it copies, the way a link reads the library build_implicit
            // builds. A producer already built answers at once.
            if let Some(owner) = file
                .file_name()
                .and_then(|name| self.producers.get(&name.to_string_lossy().into_owned()))
                .cloned()
            {
                self.build_target_in(&owner.0, &owner.1, Some(settings.configuration()))?;
            }
            // A product of a target this build does not build — the
            // watchOS app of an SDK that is not installed, built for
            // xros alone — is skipped naming the file: this build
            // produces iphoneos code, and the file's producer names no
            // product it builds. Every copy whose producer this build
            // builds is built above, and its file exists.
            if !file.exists() {
                self.warn(format!(
                    "copied file not found: {}: its producer builds no product this build produces",
                    file.display()
                ));
                continue;
            }
            // The products-directory spec joins `dstPath` against the build
            // directory, where `$(CONTENTS_FOLDER_PATH)` is the bundle's own
            // name: "My App.app/Watch" is the bundle's `Watch`, not a
            // directory named for the bundle nested inside the bundle.
            let base = match directory.split_once('/') {
                Some((head, rest))
                    if head == dir.file_name().unwrap_or_default().to_string_lossy() =>
                {
                    dir.join(rest)
                }
                _ => dir.join(&directory),
            };
            std::fs::create_dir_all(&base)?;
            // An xcframework embeds the framework of its slice for this
            // build, as Xcode's embed copies the processed slice.
            let file = if file.extension().is_some_and(|e| e == "xcframework") {
                match xcframework_slice(&file, &self.arch) {
                    Ok((slice, name)) if slice.join(format!("{name}.framework")).is_dir() => {
                        slice.join(format!("{name}.framework"))
                    }
                    // A library slice is linked, and carries nothing to embed.
                    _ => continue,
                }
            } else {
                file
            };
            if headerless && file.is_dir() {
                // Xcode's embed copy leaves a framework's build interface
                // behind: `builtin-copy -exclude Headers -exclude
                // PrivateHeaders -exclude Modules`.
                let to = base.join(file.file_name().unwrap_or_default());
                copy_tree_except(&file, &to, &["Headers", "PrivateHeaders", "Modules"])?;
            } else {
                copy_into(&file, &base)?;
            }
        }
        Ok(())
    }

    /// The bundle's Info.plist: the project's own plist, preprocessed when
    /// `INFOPLIST_PREPROCESS` says so, then completed.
    fn bundle_plist(
        &self,
        settings: &Settings,
        work: &Path,
        package: PackageType,
    ) -> Result<Dictionary> {
        let mut plist = self.read_plist(settings, work)?;
        // The keys the interface compiles left join the bundle: an iOS
        // interface adds none, the measure says, and the merge is a no-op.
        for (key, value) in self.interface_keys.get(work).into_iter().flatten() {
            plist.insert(key.clone(), value.clone());
        }
        // The icon actool compiled from the target's asset catalog, when the
        // build named one, keys the bundle's CFBundleIcons.
        finish_plist(&mut plist, settings, None, None, package)?;
        for (key, value) in self.asset_keys.get(work).into_iter().flatten() {
            plist.insert(key.clone(), value.clone());
        }
        Ok(plist)
    }

    fn read_plist(&self, settings: &Settings, work: &Path) -> Result<Dictionary> {
        let Some(path) = settings.info_plist() else {
            return Ok(Dictionary::new());
        };
        if !settings.flag("INFOPLIST_PREPROCESS", false) {
            return read_plist_file(&path);
        }
        let out = work.join("Info.preprocessed.plist");
        let text = self.preprocess_plist(settings, &path, &out)?;
        std::fs::remove_file(&out).ok();
        plist::Value::from_reader(std::io::Cursor::new(text.as_bytes()))
            .map_err(|e| Error::msg(format!("cannot read {}: {e}", path.display())))?
            .into_dictionary()
            .ok_or_else(|| Error::msg(format!("{} is not a plist", path.display())))
    }

    /// Run the C preprocessor over a plist, including the prefix header
    /// `INFOPLIST_PREFIX_HEADER` names. One app's plist uses a macro that header
    /// defines for its alternate icons, which is what makes preprocessing
    /// necessary at all.
    fn preprocess_plist(&self, settings: &Settings, path: &Path, out: &Path) -> Result<String> {
        let mut cmd = Command::new(&self.tools.clang);
        cmd.env_remove("SDKROOT");
        cmd.arg("-E").arg("-P").arg("-x").arg("c");
        if let Some(header) = settings.get("INFOPLIST_PREFIX_HEADER") {
            cmd.arg("-include").arg(header);
        }
        cmd.arg(path).arg("-o").arg(out);
        run(&mut cmd, "clang (Info.plist preprocessing)")?;
        std::fs::read_to_string(out)
            .map_err(|e| Error::msg(format!("cannot read {}: {e}", out.display())))
    }
}

/// A C-family compile a batch plans: up to date, or to run.
enum Planned {
    Fresh(PathBuf),
    Run(Box<Compile>),
}

/// A C-family compile that runs: the source, the object it writes, the
/// command that writes it, and what the build records of it.
struct Compile {
    source: Source,
    object: PathBuf,
    cmd: Command,
    signature: String,
    deps: PathBuf,
    objc: bool,
    /// The times it ran and failed: an Objective-C compile whose header
    /// spelling was repaired runs again.
    attempts: u32,
}

/// Run `commands` side by side, as many at once as the host has cores, and
/// give their outputs in their order. Once one fails, the ones that have
/// not started are left unrun, as Xcode's build stops starting tasks at
/// its first error: theirs is `None`.
fn run_side_by_side(
    commands: Vec<&mut Command>,
) -> Vec<Option<std::io::Result<std::process::Output>>> {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;
    let count = commands.len();
    let jobs = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(count);
    let queue = Mutex::new(commands.into_iter().enumerate());
    let results = Mutex::new(Vec::with_capacity(count));
    let failed = AtomicBool::new(false);
    std::thread::scope(|scope| {
        for _ in 0..jobs {
            scope.spawn(|| loop {
                if failed.load(Ordering::Relaxed) {
                    break;
                }
                let Some((index, cmd)) = queue.lock().unwrap_or_else(|e| e.into_inner()).next()
                else {
                    break;
                };
                let output = cmd.output();
                if !matches!(&output, Ok(output) if output.status.success()) {
                    failed.store(true, Ordering::Relaxed);
                }
                results
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((index, output));
            });
        }
    });
    let mut ordered: Vec<_> = (0..count).map(|_| None).collect();
    for (index, output) in results.into_inner().unwrap_or_else(|e| e.into_inner()) {
        ordered[index] = Some(output);
    }
    ordered
}

/// What a module's Swift compile wrote: the objects its link takes, and the
/// constant values App Intents metadata is extracted from.
struct SwiftOutputs {
    objects: Vec<PathBuf>,
    const_values: Vec<PathBuf>,
}

/// Put the Swift module a compile wrote at `emitted` - and what the compile
/// wrote beside it, its documentation and source information - where the
/// module's dependents read it, in `module`'s directory. `emitted`'s own
/// directory holds this module's files alone, under the names `module`
/// gives them. Each file is written only when its bytes changed: a
/// dependent's compile reads the module's time, and a module whose
/// interface an edit left alone keeps it.
fn publish_swift_module(emitted: &Path, module: &Path) -> Result<()> {
    let (Some(from), Some(to)) = (emitted.parent(), module.parent()) else {
        return Ok(());
    };
    for file in buildcache::files(from) {
        let Ok(relative) = file.strip_prefix(from) else {
            continue;
        };
        let destination = to.join(relative);
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent)?;
        }
        buildcache::write_if_changed(&destination, &std::fs::read(&file)?)?;
    }
    Ok(())
}

/// The unwinding stub Rust builds into every binary's C runtime, under
/// the name the Mach-O symbol table gives it.
const RUST_EH_PERSONALITY: &str = "_rust_eh_personality";

/// A name for one archive's link-time cache entries: its path and size.
fn archive_key(archive: &Path) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    archive.hash(&mut hasher);
    if let Ok(meta) = std::fs::metadata(archive) {
        meta.len().hash(&mut hasher);
    }
    format!("{:016x}", hasher.finish())
}

/// Everything one compile, link or archive step reads.
struct Job<'a> {
    tools: &'a Tools,
    settings: &'a Settings,
    /// The target being built: its phases say what the bundle carries, and
    /// a framework's own Swift sources read the clang module that carries.
    target: &'a Target<'a>,
    sdk: &'a SdkPaths,
    /// The configuration the request named: the Release link dead-strips,
    /// as Xcode's per-configuration setting says.
    configuration: Option<String>,
    triple: String,
    arch: String,
    work: &'a Path,
    /// What is being built, because a product type asks for things no build
    /// setting says: an app extension is entered at Foundation's `start`.
    kind: TargetKind,
    /// The package flags the target's compiles and links read.
    pkgs: &'a PackageFlags,
    /// The build's products directory: a framework this project builds
    /// answers `import`, `-framework` and `#include <Name/Name.h>` from
    /// there, where its build wrote the bundle.
    products: &'a Path,
    /// The framework search paths of the frameworks this target links, and
    /// of the frameworks those link: a consumer of a framework's module
    /// reads the modules that module reads itself, from the directories its
    /// producer's own settings name.
    dep_framework_paths: Vec<PathBuf>,
    /// The build's record of the steps it ran.
    cache: &'a RefCell<BuildCache>,
}

impl Job<'_> {
    /// Compile a batch of C-family sources into their object files, as
    /// Xcode's build does: the compiles that are not up to date run side by
    /// side, as many at once as the host has cores. The objects come back in
    /// the batch's order, the order the link reads them in.
    fn compile_all(&self, sources: Vec<Source>) -> Result<Vec<PathBuf>> {
        let mut objects = Vec::with_capacity(sources.len());
        let mut queue = Vec::new();
        for source in sources {
            match self.plan_compile(source)? {
                Planned::Fresh(object) => objects.push(object),
                Planned::Run(compile) => {
                    objects.push(compile.object.clone());
                    self.cache.borrow_mut().forget(&compile.object);
                    tracing::debug!("compiling {}", compile.source.path.display());
                    tracing::debug!("clang: {:?}", compile.cmd);
                    queue.push(compile);
                }
            }
        }
        while !queue.is_empty() {
            let outputs =
                run_side_by_side(queue.iter_mut().map(|compile| &mut compile.cmd).collect());
            let mut again = Vec::new();
            let mut failed = false;
            for (mut compile, output) in queue.into_iter().zip(outputs) {
                let output = match output {
                    // Left unrun after a compile beside it failed.
                    None => {
                        again.push(compile);
                        continue;
                    }
                    Some(output) => {
                        output.map_err(|e| Error::msg(format!("cannot run clang: {e}")))?
                    }
                };
                let text = String::from_utf8_lossy(&output.stderr).into_owned();
                if output.status.success() {
                    // What clang said of a source that compiled: its warnings.
                    if !compile.objc {
                        print!("{}", String::from_utf8_lossy(&output.stdout));
                        eprint!("{text}");
                    }
                    self.record_dependencies(
                        &compile.object,
                        compile.signature,
                        &compile.deps,
                        &[],
                    );
                    continue;
                }
                // An Objective-C compile gets one repair, the one a macOS
                // filesystem performs by itself: a header the source asks for
                // by a spelling the case-sensitive filesystem does not carry
                // is linked to the file the tree has. Anything else clang
                // reports - a call with no visible declaration, a type the
                // header cannot name - is the source's own error. This build
                // does not invent declarations in the generated header to
                // hide one; the compile fails with clang's diagnostics.
                compile.attempts += 1;
                if compile.objc
                    && compile.attempts < 10
                    && self.repair_case(&compile.source, &text)?
                {
                    again.push(compile);
                    continue;
                }
                if compile.objc {
                    for line in text.lines() {
                        tracing::error!("clang: {line}");
                    }
                } else {
                    print!("{}", String::from_utf8_lossy(&output.stdout));
                    eprint!("{text}");
                    tracing::error!(
                        "clang failed on {}: {}",
                        compile.source.path.display(),
                        output.status
                    );
                }
                failed = true;
            }
            if failed {
                return Err(Error::msg("clang failed".to_owned()));
            }
            queue = again;
        }
        Ok(objects)
    }

    /// The compile of one C-family source: its command, or the object a
    /// compile under the same command already wrote from the same inputs.
    fn plan_compile(&self, source: Source) -> Result<Planned> {
        let dir = self.work.join("Objects");
        std::fs::create_dir_all(&dir)?;
        let object = dir.join(object_name(&source.path));

        let mut cmd = Command::new(&self.tools.clang);
        cmd.env_remove("SDKROOT");
        cmd.arg("-target").arg(&self.triple);
        cmd.arg("-isysroot").arg(&self.sdk.sdk);
        // Xcode compiles a target's C-family sources with its prefix header
        // included first, so the macros it declares answer the source.
        if let Some(header) = self.settings.prefix_header() {
            cmd.arg("-include").arg(header);
        }
        cmd.arg("-c").arg(&source.path).arg("-o").arg(&object);
        if self.extension_api_only() {
            cmd.arg("-fapplication-extension");
        }
        // The C dialect is a C setting; ARC is only read by Objective-C, and
        // clang warns about it elsewhere.
        if matches!(source.kind, FileType::C | FileType::ObjC) {
            if let Some(standard) = self.settings.c_language_standard() {
                cmd.arg(format!("-std={standard}"));
            }
        }
        if matches!(source.kind, FileType::ObjC | FileType::ObjCxx) {
            cmd.arg(if self.settings.objc_arc() {
                "-fobjc-arc"
            } else {
                "-fno-objc-arc"
            });
        }
        // Xcode imports system headers as modules, and a module records what
        // its headers need: the libraries they use travel into the object file
        // as linker options, and the linker picks them up there. Compile
        // without modules and the record is missing - a project that names no
        // frameworks itself, like one app's extension, then links with no
        // Foundation, no UIKit and no Objective-C runtime, and no build
        // setting says otherwise.
        if uses_modules(
            source.kind,
            self.settings.flag("CLANG_ENABLE_MODULES", true),
        ) {
            cmd.arg("-fmodules").arg(format!(
                "-fmodules-cache-path={}",
                self.work.join("ModuleCache").display()
            ));
            if source.kind == FileType::ObjCxx {
                cmd.arg("-fcxx-modules");
            }
            // A framework that defines a module compiles its own sources as
            // that module, the way Xcode names it to clang: its headers are
            // then read as text, never imported. SignalServiceKit's sources
            // include a header by its bare name and again through the
            // umbrella `<SignalServiceKit/SignalServiceKit.h>`, and read as
            // the module the second time they define every class twice.
            if self.settings.flag("DEFINES_MODULE", false) {
                cmd.arg(format!("-fmodule-name={}", self.swift_module()));
            }
        }
        // A package's module imported by a source builds here, in clang's
        // implicit module build, with this line's flags; SwiftPM compiles a
        // package's C-family targets with -Wno-incomplete-umbrella, whose
        // diagnostic clang makes an error by default, and one pod's
        // umbrella omits headers of its own.
        cmd.arg("-Wno-incomplete-umbrella");
        for define in self.settings.c_defines() {
            cmd.arg("-D").arg(define);
        }
        for path in self.search(self.settings.header_search_paths()) {
            cmd.arg("-I").arg(path);
        }
        // The directories that answer a bare `#include "Name.h"`: what a build
        // rule generated, and the project's own headers. Xcode answers both
        // from a headermap, and no search path of the target says they exist.
        for dir in self.header_dirs() {
            cmd.arg("-I").arg(dir);
        }
        // A package's C targets are read through the module maps its build
        // wrote, and its headers searched like any other.
        for dir in &self.pkgs.includes {
            cmd.arg("-I").arg(dir);
        }
        // A binary target's headers answer `#include <Name/Name.h>` from the
        // framework, the same search path the link's `-F` names.
        for dir in &self.pkgs.framework_dirs {
            cmd.arg("-F").arg(dir);
        }
        for dir in self.framework_paths() {
            cmd.arg("-F").arg(dir);
        }
        for map in &self.pkgs.module_maps {
            // clang's driver takes the path joined to the flag: passed as a
            // separate argument, `-fmodule-map-file` is an unknown argument,
            // and the path falls out as a positional input.
            cmd.arg(format!("-fmodule-map-file={}", map.display()));
        }
        for path in &self.sdk.includes {
            cmd.arg("-I").arg(path);
        }
        if let Some(level) = c_optimization(self.settings.gcc_optimization().as_deref()) {
            cmd.arg(level);
        }
        if self.debug_info() {
            cmd.arg("-g");
        }
        for flag in self.settings.other_c_flags() {
            cmd.arg(flag);
        }
        // A source's own flags, added last as Xcode appends them: the
        // CocoaPods file that speaks manual reference counting carries
        // -fno-objc-arc on its build file, and it answers over the target's
        // own -fobjc-arc.
        for flag in &source.compiler_flags {
            cmd.arg(flag);
        }
        let objc = matches!(source.kind, FileType::ObjC | FileType::ObjCxx);
        if objc {
            // The case fixture: where a header's requested spelling is
            // linked to the file the filesystem carries, for a quoted
            // include that names no path to fall back to.
            cmd.arg("-I").arg(self.work.join("CaseFix"));
        }
        // The headers the compile reads, as Xcode has clang list them: the
        // next build compiles the source again when one of them changes.
        let deps = object.with_extension("d");
        cmd.arg("-MMD").arg("-MF").arg(&deps);
        let signature = buildcache::signature(&cmd, &[]);
        if self.cache.borrow_mut().is_fresh(&signature, &[&object]) {
            return Ok(Planned::Fresh(object));
        }
        Ok(Planned::Run(Box::new(Compile {
            source,
            object,
            cmd,
            signature,
            deps,
            objc,
            attempts: 0,
        })))
    }

    /// Record that the step writing `output` ran under `signature`, having
    /// read what its dependency file `deps` names and `also`. A dependency
    /// file that cannot be read records nothing: the step runs next time.
    fn record_dependencies(&self, output: &Path, signature: String, deps: &Path, also: &[PathBuf]) {
        self.record_dependency_files(output, signature, &[deps.to_path_buf()], also);
    }

    /// As [`record_dependencies`], from every dependency file of `files`
    /// the step wrote; none at all records nothing.
    fn record_dependency_files(
        &self,
        output: &Path,
        signature: String,
        files: &[PathBuf],
        also: &[PathBuf],
    ) {
        let dir = std::env::current_dir().unwrap_or_default();
        let mut inputs = Vec::new();
        let mut read = false;
        for file in files {
            if let Ok(text) = std::fs::read_to_string(file) {
                inputs.extend(buildcache::make_dependencies(&text, &dir));
                read = true;
            }
        }
        if !read {
            return;
        }
        inputs.extend(also.iter().cloned());
        self.cache.borrow_mut().record(output, signature, inputs);
    }

    /// A header an Objective-C source asks for by a spelling the filesystem
    /// does not carry. Xcode builds on a case-insensitive filesystem: a
    /// source imports `BOXItemPickerTableViewCell.h` for the header the tree
    /// carries as `BoxItemPickerTableViewCell.h`, and macOS answers the
    /// spelling the source wrote. A case-sensitive filesystem answers "file
    /// not found". The requested spelling is linked to the file that exists,
    /// in a directory the compile searches, and the source is compiled
    /// again - the file the source sees is the file the tree has.
    fn repair_case(&self, source: &Source, text: &str) -> Result<bool> {
        let dir = self.work.join("CaseFix");
        let mut roots: Vec<PathBuf> = self
            .search(self.settings.header_search_paths())
            .into_iter()
            .chain(self.header_dirs())
            .collect();
        if let Some(parent) = source.path.parent() {
            roots.insert(0, parent.to_path_buf());
        }
        let mut fixed = false;
        for line in text.lines().filter(|line| line.ends_with("file not found")) {
            let Some(name) = line.split('\'').nth(1) else {
                continue;
            };
            let requested = Path::new(name);
            let stem = match requested.file_name() {
                Some(stem) => stem,
                None => continue,
            };
            let link = dir.join(requested);
            if link.symlink_metadata().is_ok() {
                continue;
            }
            // The file the filesystem carries under a spelling of its own:
            // the same name read without regard to case, the rule macOS's
            // filesystem answers by.
            let found = roots
                .iter()
                .flat_map(|root| std::fs::read_dir(root).ok().into_iter())
                .flat_map(|entries| entries.filter_map(|entry| entry.ok()))
                .map(|entry| entry.path())
                .find(|path| {
                    path.is_file()
                        && path.file_name().is_some_and(|leaf| {
                            leaf != stem
                                && leaf
                                    .to_string_lossy()
                                    .eq_ignore_ascii_case(&stem.to_string_lossy())
                        })
                });
            let Some(found) = found else { continue };
            if let Some(parent) = link.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::os::unix::fs::symlink(&found, &link)?;
            tracing::debug!("linking {name} to {}", found.display());
            fixed = true;
        }
        Ok(fixed)
    }

    /// Whether the target's Swift sources compile against the clang module
    /// of their own framework: a framework that defines a module needs the
    /// umbrella header its module map declares - the `<Module>.h` its
    /// Headers phase publishes, the same one `framework_headers` writes the
    /// map around - and Xcode hands that module to swiftc as the target's
    /// underlying module.
    fn underlying_module(&self) -> bool {
        let umbrella = format!("{}.h", module_name(&self.settings.product_name()));
        self.kind == TargetKind::Framework
            && self.settings.flag("DEFINES_MODULE", false)
            && self
                .target
                .public_headers(self.settings)
                .iter()
                .any(|header| {
                    header
                        .file_name()
                        .is_some_and(|name| name == umbrella.as_str())
                })
    }

    /// swiftc's flags for this target, up to the point the inputs are added.
    /// `debug` says whether the job carries debug info: a compile's object
    /// wants it, a link's driver job reads it as a request for a dSYM.
    /// The module a Swift compile names itself: `PRODUCT_MODULE_NAME` when
    /// the target declares one - CocoaPods builds the `Futures` pod as
    /// the module `Promises`, the name its sources, its module map and its
    /// generated header carry - the product name's identifier otherwise.
    fn swift_module(&self) -> String {
        let name = self
            .settings
            .get("PRODUCT_MODULE_NAME")
            .unwrap_or_else(|| self.settings.product_name());
        module_name(&name)
    }

    fn swift_base(&self, debug: bool) -> Command {
        let mut cmd = Command::new(&self.tools.swiftc);
        cmd.env_remove("SDKROOT");
        cmd.arg("-sdk").arg(&self.sdk.sdk);
        cmd.arg("-target").arg(&self.triple);
        // The bundle's Swift resources, the way `--swift-sdk` hands them over.
        cmd.arg("-resource-dir").arg(&self.sdk.swift_resources);
        // The toolset's linker, by path: swiftc has no toolset support.
        cmd.arg("-tools-directory").arg(&self.sdk.tools_dir);
        cmd.arg("-use-ld=lld");
        if let Some(ld) = &self.sdk.linker {
            cmd.arg(format!("-ld-path={}", ld.display()));
        }
        // The bundle's macro plugins, the pair SwiftBuild's Swift jobs get:
        // `#Preview`, `@State` and friends answer from the bundle's macro
        // server, which the driver's own toolchain does not carry.
        if let Some((plugins, server)) = &self.sdk.macro_plugins {
            cmd.arg("-Xfrontend")
                .arg("-external-plugin-path")
                .arg("-Xfrontend")
                .arg(format!("{}#{}", plugins.display(), server.display()));
        }
        // The cross-import overlays an SDK module names for a pair of
        // imports load in each file that imports both sides: an app's
        // `import MediaIntents` beside `import AppIntents` reaches
        // `AudioSearch`'s `_SystemIntentValue` conformance through
        // `_MediaIntents_AppIntents`, and a file that imports one side alone
        // sees neither the overlay nor what it re-exports - Signal's own
        // `Future` and `Subscription` stay its own beside Combine's. Xcode's
        // compiles load them so; the driver leaves them off for this host.
        cmd.arg("-Xfrontend").arg("-enable-cross-import-overlays");
        cmd.arg("-Xcc")
            .arg("-isysroot")
            .arg("-Xcc")
            .arg(&self.sdk.sdk);
        for path in &self.sdk.includes {
            cmd.arg("-I").arg(path);
        }
        for path in &self.sdk.libraries {
            cmd.arg("-L").arg(path);
        }
        // Swift objects autolink the toolchain's compatibility libraries -
        // swiftCompatibility56, swiftCompatibilityPacks - and the linker
        // reads them from the toolchain's Swift runtime for the device
        // triple, beside the resource directory, not in the SDK's usr/lib.
        let compat = self.sdk.swift_resources.join("iphoneos");
        if compat.is_dir() {
            cmd.arg("-L").arg(compat);
        }
        let version = self.settings.swift_version();
        cmd.arg("-swift-version").arg(language_version(&version));
        // The upcoming features a project checked reach the compiler under
        // the names it gives them. One app turns them all on at the project
        // level, and without `InternalImportsByDefault` the 6.4 compiler
        // answers a module that writes `private import M` beside a plain
        // `import M` with "ambiguous implicit access level" - a diagnostic
        // the project's pinned compiler never raised.
        for feature in self.settings.upcoming_features() {
            cmd.arg("-enable-upcoming-feature").arg(feature);
        }
        // A target names its Swift module with PRODUCT_MODULE_NAME when it
        // declares one: CocoaPods builds the Futures pod as the module
        // `Promises` - the name its sources and its module map carry - and
        // `-import-underlying-module` looks the underlying module up by the
        // compile's module name, so the target's name would answer nothing.
        cmd.arg("-module-name").arg(self.swift_module());
        if debug {
            cmd.arg("-g");
        }
        if let Some(header) = self.settings.bridging_header() {
            cmd.arg("-import-objc-header").arg(header);
        }
        // Code built for an extension's process checks its availability as
        // an extension: Signal's SignalServiceKit guards an iOS 16 property
        // with `#available(iOSApplicationExtension 16.0, *)`, which the
        // compiler answers only in this mode, and a 15.0 target fails it.
        if self.extension_api_only() {
            cmd.arg("-application-extension");
        }
        // Xcode hands the embedded clang importer the target's prefix
        // header, so the macros it declares answer the C headers the module
        // reads: MediaRTC's prefix header imports UIKit, which carries
        // TargetConditionals.h, and its rtccore.h guards the iOS API with
        // `#if defined(TARGET_OS_IOS)` - read without it, the guarded types
        // are missing from scope entirely.
        // Xcode reads a target's prefix header solely in clang compiles of
        // its C-family sources; a Swift compile never sees it. One app
        // imports a header the repo dropped in its prefix header and
        // compiles no C-family source, so Xcode builds it with the file
        // absent - passing it to swiftc fails the module scan the Swift
        // importer runs.
        // A package's C modules answer this compile's imports by building in
        // the importer, which reads this line's flags - so they must carry
        // SwiftPM's own: SwiftPM compiles a package's C-family targets with
        // -Wno-incomplete-umbrella, whose diagnostic clang makes an error by
        // default, and one pod's umbrella omits headers of its own.
        cmd.arg("-Xcc").arg("-Wno-incomplete-umbrella");
        // A framework that defines a module compiles its Swift sources
        // against that module, the way Xcode compiles a pod framework: the
        // umbrella its module map declares - the `<Module>.h` its Headers
        // phase publishes - reaches swiftc as the target's *underlying
        // module*, so Foundation, which MediaRTC's umbrella imports,
        // answers the `Thread`, `Data` and `Date` its sources import no
        // Swift module for.
        if self.underlying_module() {
            cmd.arg("-import-underlying-module");
        }
        for condition in self.settings.swift_conditions() {
            cmd.arg("-D").arg(condition);
        }
        for path in self.search(self.settings.header_search_paths()) {
            cmd.arg("-I").arg(&path);
            clang_flag(&mut cmd, "-I", &path);
        }
        for dir in self.header_dirs() {
            cmd.arg("-I").arg(&dir);
            clang_flag(&mut cmd, "-I", &dir);
        }
        // A package's Swift modules answer `import` the way a built framework
        // does; its C targets are read through the module maps its build wrote.
        for dir in &self.pkgs.modules {
            cmd.arg("-I").arg(dir);
        }
        for dir in &self.pkgs.includes {
            cmd.arg("-I").arg(dir);
            clang_flag(&mut cmd, "-I", dir);
        }
        // The framework's headers answer `#include <Name/Name.h>`, and its
        // clang module answers `import Name`, from this search path - in the
        // importer's view as well as swiftc's.
        for dir in &self.pkgs.framework_dirs {
            cmd.arg("-F").arg(dir);
            clang_flag(&mut cmd, "-F", dir);
        }
        for map in &self.pkgs.module_maps {
            // Joined, not a pair: clang's driver knows only the `=` form.
            cmd.arg("-Xcc")
                .arg(format!("-fmodule-map-file={}", map.display()));
        }
        for dir in self.framework_paths() {
            cmd.arg("-F").arg(&dir);
            clang_flag(&mut cmd, "-F", &dir);
        }
        for path in self.search(self.settings.library_search_paths()) {
            cmd.arg("-L").arg(path);
        }
        // CocoaPods names the module directories of the pods a target
        // imports: the podfile's xcconfig spells them in SWIFT_INCLUDE_PATHS
        // - AppCheckCore reads the `Promises` module from the directory the
        // Promises library was built to, where its archive and its
        // `.swiftmodule` rest beside it.
        for path in self.search(self.settings.swift_include_paths()) {
            cmd.arg("-I").arg(path);
        }
        // An app's CocoaPods settings name every pod's library directory for
        // the link. Each carries the module a Swift import reads, so the
        // directories this build writes join the module search; a toolchain
        // directory named for `-L` - the SDK's own `usr/lib/swift` - would
        // shadow the SDK's modules, so paths outside the products root stay
        // out of the Swift compile.
        let root = self.products.parent().unwrap_or(self.products);
        for path in self.search(self.settings.library_search_paths()) {
            if path.starts_with(root) {
                cmd.arg("-I").arg(path);
            }
        }
        cmd.arg("-module-cache-path")
            .arg(self.work.join("ModuleCache"));
        // The flags the project adds. OTHER_SWIFT_FLAGS reach the compile
        // verbatim: a project's `-warnings-as-errors` is its own contract
        // with its sources, and a warning a build hides is a defect the
        // build keeps. Availability is the toolchain's answer for the SDK
        // it ships, and a check dropped to pass a compile is a check the
        // shipping binary never had.
        cmd.args(self.settings.other_swift_flags());
        cmd
    }

    /// Link a target whose Swift sources compiled to objects, with swiftc as
    /// the driver: the Swift runtime the objects need and the entry point
    /// they carry reach the link the way a Swift compile's own link job
    /// would give them.
    fn link_swift(
        &self,
        objects: &[PathBuf],
        links: &[Link],
        binary: &Path,
        install_name: Option<&str>,
    ) -> Result<()> {
        check_files(links)?;
        // The driver reads `-g` as a request for a dSYM of the linked binary
        // and runs dsymutil for it - a job this toolchain's dsymutil crashes
        // on for an object of a large whole-module app's size: the ServiceKit framework
        // linked clean and the step died on "generate-dSYM command failed due
        // to signal 11". Debug info lives in the objects, where a debugger
        // reads them from; the link asks for none, and the driver never
        // reaches for dsymutil.
        let mut cmd = self.swift_base(false);
        // A framework's binary is a dynamic library, named by the install
        // name the programs that link it carry.
        if let Some(name) = install_name {
            cmd.arg("-emit-library");
            cmd.arg("-Xlinker")
                .arg("-install_name")
                .arg("-Xlinker")
                .arg(name);
        }
        cmd.args(objects);
        // The package's objects come after the target's own: they carry the
        // code its dylibs would have exported.
        cmd.args(&self.pkgs.objects);
        // A package's static products ride the link as the objects the build
        // wrote: merge_objects above collected them, its own targets' code
        // included, so the code is in the binary once. The archives that
        // remain here are the binary slices' own, whose code the loose
        // objects do not carry. The SDK's dynamic products are linked by
        // name, from the directory they were built in, and the rpath below
        // is where the bundle's `Frameworks` directory answers them at run
        // time.
        cmd.args(&self.pkgs.archives);
        for dir in &self.pkgs.lib_dirs {
            cmd.arg("-L").arg(dir);
        }
        for name in &self.pkgs.libs {
            cmd.arg("-l").arg(name);
        }
        for dir in &self.pkgs.framework_dirs {
            cmd.arg("-F").arg(dir);
        }
        for framework in &self.pkgs.frameworks {
            cmd.arg("-framework")
                .arg(framework.file_stem().unwrap_or_default());
        }
        if !self.pkgs.dylibs.is_empty() || !self.pkgs.frameworks.is_empty() {
            cmd.arg("-Xlinker")
                .arg("-rpath")
                .arg("-Xlinker")
                .arg("@executable_path/Frameworks");
        }
        self.link_flags(links, &mut cmd)?;
        for path in self.settings.runpath_search_paths() {
            cmd.arg("-Xlinker").arg("-rpath").arg("-Xlinker").arg(path);
        }
        for flag in self.settings.other_ld_flags() {
            cmd.arg("-Xlinker").arg(flag);
        }
        // Swift objects record the runtime they need as autolink metadata,
        // which the bundle's ld64.lld ignores for iOS: the link names the
        // libraries itself, as the toolset's SwiftPM links do.
        for lib in crate::sdk::swift_link_libraries() {
            cmd.arg("-Xlinker").arg(format!("-l{lib}"));
        }
        // The platform's compiler-rt, as clang's driver ends a link with it.
        if let Some(runtime) = &self.sdk.runtime {
            cmd.arg("-Xlinker").arg(runtime);
        }
        // Xcode's Release builds dead-strip every link - the setting's name
        // says so - and its linker checks duplicate symbols after the
        // strip. Two Rust archives can reach one binary, libcore's and
        // paykit's, and each carries a strong `rust_eh_personality`;
        // Xcode links both, and the strip removes the loser. The ld64.lld
        // port defaults to the pre-strip check, so the tolerance is spelled
        // out beside the strip.
        if self.configuration.as_deref() == Some("Release") {
            cmd.arg("-Xlinker").arg("-dead_strip");
            // ld64.lld's own word; Apple's ld64 already lets them coexist.
            if self.sdk.linker_version.is_none() {
                cmd.arg("-Xlinker").arg("--dead-strip-duplicates");
            }
        }
        self.product_type_flags(&mut cmd);
        cmd.arg("-o").arg(binary);
        // One strong `rust_eh_personality` to the link: the Rust archives
        // this target links each define the unwinding stub, and Xcode's
        // linker lets the copies coexist. ld64.lld does not, so every
        // carrier after the first keeps its copy under a private name.
        let cmd = self.rust_eh_personality_hygiene(cmd)?;
        self.run_link(cmd, binary, "swiftc")
    }

    /// Keep the link to one global `rust_eh_personality`. Rust archives
    /// define the unwinding stub strongly, each by its own rustc's build;
    /// paykit's, libcore's and rtccore's reach one app binary,
    /// and Xcode's linker lets the copies coexist. ld64.lld reports every
    /// copy after the first as a duplicate - and its dead-strip tolerance
    /// cannot help, because live code references the stub and keeps every
    /// copy out of the strip's reach. The first carrier keeps the name;
    /// every carrier after it keeps its copy under a private name, in a
    /// cached copy of the archive. A Mach-O object reaches its symbols
    /// through its symbol table, so the rename carries the definition's
    /// own references with it, and the references the rest of the link
    /// carries bind to the definition that kept the name.
    fn rust_eh_personality_hygiene(&self, cmd: Command) -> Result<Command> {
        let toolset = &self.sdk.tools_dir;
        let objdump = toolset.join("llvm-objdump");
        let objcopy = toolset.join("llvm-objcopy");
        let cache = self
            .products
            .parent()
            .unwrap_or(self.products)
            .join("rust-eh");
        std::fs::create_dir_all(&cache)?;
        let mut args: Vec<OsString> = cmd.get_args().map(OsString::from).collect();
        let scan = args.clone();
        let mut keeper = false;
        let mut renamed = 0;
        for (index, arg) in scan.iter().enumerate() {
            let path = Path::new(arg);
            if path.extension() != Some(OsStr::new("a"))
                || !path.is_file()
                || !self.defines_rust_eh_personality(&objdump, path, &cache)?
            {
                continue;
            }
            if keeper {
                renamed += 1;
                args[index] = self
                    .private_rust_eh_personality(&objcopy, &cache, path, renamed)?
                    .into_os_string();
            } else {
                keeper = true;
            }
        }
        if renamed == 0 {
            return Ok(cmd);
        }
        let mut fresh = Command::new(cmd.get_program());
        for (key, value) in cmd.get_envs() {
            match value {
                Some(value) => {
                    fresh.env(key, value);
                }
                None => {
                    fresh.env_remove(key);
                }
            }
        }
        fresh.args(&args);
        Ok(fresh)
    }

    /// True when the archive defines the stub: llvm-objdump's global
    /// symbol-table entry, asked once per archive and kept as a marker
    /// file - llvm-nm hides some of the definitions, rtccore's among them.
    fn defines_rust_eh_personality(
        &self,
        objdump: &Path,
        archive: &Path,
        cache: &Path,
    ) -> Result<bool> {
        let marker = cache.join(archive_key(archive));
        if let Ok(text) = std::fs::read_to_string(&marker) {
            return Ok(text == "def");
        }
        let output = Command::new(objdump).arg("--syms").arg(archive).output()?;
        let defines = String::from_utf8_lossy(&output.stdout).lines().any(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            matches!(&fields[..], [_, "g", _, _, name] if *name == RUST_EH_PERSONALITY)
        });
        std::fs::write(&marker, if defines { "def" } else { "nodef" })?;
        Ok(defines)
    }

    /// The archive with its copy renamed, in a cached copy: the link reads
    /// the renamed archive, and the defining object's own references
    /// travel with its definition through the symbol table.
    fn private_rust_eh_personality(
        &self,
        objcopy: &Path,
        cache: &Path,
        archive: &Path,
        n: usize,
    ) -> Result<PathBuf> {
        let key = archive_key(archive);
        let renamed = cache.join(format!("{key}-{n}.a"));
        if !renamed.is_file() {
            let names = cache.join(format!("{key}-{n}.syms"));
            std::fs::write(
                &names,
                format!("{RUST_EH_PERSONALITY} {RUST_EH_PERSONALITY}_x{n}\n"),
            )?;
            let status = Command::new(objcopy)
                .arg("--redefine-syms")
                .arg(&names)
                .arg(archive)
                .arg(&renamed)
                .status()?;
            if !status.success() {
                return Err(Error::msg(format!(
                    "the archivist could not rename the unwinding stub in {}",
                    archive.display()
                )));
            }
        }
        Ok(renamed)
    }

    /// Whether the target's Swift compiles as one whole module, as Xcode's
    /// `SWIFT_COMPILATION_MODE = wholemodule` asks - the Release
    /// configurations of the projects Xcode creates set it - or file by
    /// file, Xcode's default and its Debug builds' mode, where an edit
    /// recompiles the files it reaches. The legacy whole-module levels of
    /// `SWIFT_OPTIMIZATION_LEVEL` name the whole-module mode too.
    fn swift_whole_module(&self) -> bool {
        match self
            .settings
            .get("SWIFT_COMPILATION_MODE")
            .as_deref()
            .map(str::trim)
        {
            Some("wholemodule") => true,
            Some("singlefile") => false,
            _ => matches!(
                self.settings.swift_optimization().as_deref().map(str::trim),
                Some("-Owholemodule" | "-OsizeWholeModule")
            ),
        }
    }

    /// Compile a module's Swift sources, and write the Objective-C interface
    /// header under `DerivedSources`, where Xcode's `DERIVED_SOURCES_DIR`
    /// puts it and a script phase of a dependent pod copies it from. Xcode
    /// orders a mixed target the same way: the Swift compile runs first and
    /// its `<Module>-Swift.h` answers the Objective-C sources that import
    /// it. A framework's compile also writes the Swift module at `module`,
    /// the file the bundle's `Modules` carries so a dependent's `import
    /// Name` reads it. `name` names the object a whole-module compile
    /// writes; a file-by-file compile writes one object per source, and the
    /// driver's incremental build compiles again only the sources an edit
    /// reaches, as Xcode's Debug builds do.
    fn compile_swift(
        &self,
        swift: &[PathBuf],
        name: &str,
        module: Option<&Path>,
        const_values: bool,
    ) -> Result<SwiftOutputs> {
        let mut cmd = self.swift_base(self.debug_info());
        cmd.arg("-c");
        let whole = self.swift_whole_module();
        let module_name = self.swift_module();
        let dir = if whole {
            self.work.to_path_buf()
        } else {
            self.work.join("SwiftObjects")
        };
        std::fs::create_dir_all(&dir)?;
        // The driver finds a source's outputs in its output file map by the
        // path the command line spells, so both spell it absolute.
        let cwd = std::env::current_dir().unwrap_or_default();
        let swift: Vec<PathBuf> = swift.iter().map(|source| cwd.join(source)).collect();
        let mut also = swift.clone();
        // The constant values App Intents metadata is extracted from: what
        // the compile records of each type that conforms to the protocols
        // Xcode lists in `SWIFT_EMIT_CONST_VALUE_PROTOCOLS`.
        if const_values {
            let list = self.work.join("const_extract_protocols.json");
            buildcache::write_if_changed(&list, crate::appintents::protocols_list().as_bytes())?;
            cmd.arg("-const-gather-protocols-list").arg(&list);
            also.push(list);
        }
        // The module is written where this target's build keeps it, and put
        // where its dependents read it only when it changed: an edit to a
        // function's body leaves the module's interface as it was, and the
        // targets that import the module are left alone. A file-by-file
        // compile writes its interface header from the module, so an app's
        // compile emits one too, as Xcode's does, for nobody to import.
        let emitted_module = match module {
            Some(module) => {
                let folder = module
                    .parent()
                    .and_then(Path::file_name)
                    .unwrap_or_default();
                Some(
                    self.work
                        .join("SwiftModule")
                        .join(folder)
                        .join(module.file_name().unwrap_or_default()),
                )
            }
            None if !whole => Some(
                self.work
                    .join("SwiftModule")
                    .join(format!("{module_name}.swiftmodule")),
            ),
            None => None,
        };
        if let Some(emitted) = &emitted_module {
            std::fs::create_dir_all(emitted.parent().unwrap_or(self.work))?;
            cmd.arg("-emit-module")
                .arg("-emit-module-path")
                .arg(emitted);
        }
        // `main.swift` *is* the entry point when a target has one: passing
        // `-parse-as-library` forbids the top-level code in it. A target whose
        // entry is an `@main` type needs the flag, so it goes in without one.
        if !swift
            .iter()
            .any(|source| source.file_name().is_some_and(|name| name == "main.swift"))
        {
            cmd.arg("-parse-as-library");
        }
        if let Some(level) = self.settings.swift_optimization() {
            cmd.args(swift_optimization_flags(&level));
        }
        let header = self
            .work
            .join("DerivedSources")
            .join(format!("{module_name}-Swift.h"));
        std::fs::create_dir_all(
            header
                .parent()
                .ok_or_else(|| Error::msg("the generated header has no directory"))?,
        )?;
        // swiftc writes its header on every compile; the build puts the
        // header where sources include it only when its text changed, so a
        // module that compiled to the same interface leaves its Objective-C
        // consumers alone.
        let emitted = self
            .work
            .join("SwiftHeader")
            .join(header.file_name().unwrap_or_default());
        std::fs::create_dir_all(emitted.parent().unwrap_or(self.work))?;
        cmd.arg("-emit-objc-header-path").arg(&emitted);
        // What the module read - its sources, the modules and headers it
        // imported - as swiftc lists it beside each object: the step runs
        // again when one of them changes.
        cmd.arg("-emit-dependencies");
        let mut objects = Vec::new();
        let mut values = Vec::new();
        let mut deps = Vec::new();
        // The driver's record of the last file-by-file compile, from which it
        // reads what an edit reaches.
        let record = dir.join(format!("{module_name}-master.swiftdeps"));
        let step;
        if whole {
            let object = self.work.join(format!("{name}.o"));
            cmd.arg("-wmo");
            if const_values {
                let path = self.work.join(format!("{name}.swiftconstvalues"));
                cmd.arg("-emit-const-values-path").arg(&path);
                values.push(path);
            }
            cmd.args(&swift);
            cmd.arg("-o").arg(&object);
            // swiftc names the file for the module, not for the object -
            // VLC's module `VLC` is compiled to `VLC_for_iOS.o` - and the
            // job that emits the module writes its own beside it.
            deps.extend([
                object.with_extension("d"),
                dir.join(format!("{module_name}.d")),
                dir.join(format!("{module_name}.emit-module.d")),
            ]);
            step = object.clone();
            objects.push(object);
        } else {
            // Xcode's file-by-file compile: the driver keeps each source's
            // dependency graph beside its object and compiles again the
            // sources an edit changed and the ones whose uses it reached,
            // in batches over the host's cores.
            let map = dir.join(format!("{module_name}-OutputFileMap.json"));
            let mut entries = serde_json::Map::new();
            entries.insert(
                String::new(),
                serde_json::json!({
                    "swift-dependencies": record,
                    "emit-module-dependencies": dir.join(format!("{module_name}.emit-module.d")),
                }),
            );
            for source in &swift {
                // A module's Swift files carry distinct names: swiftc
                // refuses one name used twice.
                let stem = source.file_stem().unwrap_or_default().to_string_lossy();
                let object = dir.join(format!("{stem}.o"));
                let mut entry = serde_json::json!({
                    "object": object,
                    "swift-dependencies": dir.join(format!("{stem}.swiftdeps")),
                    "dependencies": dir.join(format!("{stem}.d")),
                });
                if const_values {
                    let path = dir.join(format!("{stem}.swiftconstvalues"));
                    entry["const-values"] = serde_json::json!(path);
                    values.push(path);
                }
                entries.insert(source.to_string_lossy().into_owned(), entry);
                deps.push(dir.join(format!("{stem}.d")));
                objects.push(object);
            }
            deps.push(dir.join(format!("{module_name}.emit-module.d")));
            let text = serde_json::to_vec_pretty(&serde_json::Value::Object(entries))
                .map_err(|e| Error::msg(format!("the output file map: {e}")))?;
            buildcache::write_if_changed(&map, &text)?;
            let jobs = std::thread::available_parallelism().map_or(1, |n| n.get());
            cmd.arg("-incremental")
                .arg("-enable-batch-mode")
                .arg(format!("-j{jobs}"))
                .arg("-output-file-map")
                .arg(&map);
            if const_values {
                cmd.arg("-emit-const-values");
            }
            cmd.args(&swift);
            step = map;
        }
        // Xcode's own macros expand in this build's program, so a program
        // that changed is a different compile - of every source, which the
        // driver's record cannot know: the record goes, and the driver
        // compiles the module anew.
        let program = std::env::current_exe()
            .ok()
            .and_then(|exe| std::fs::metadata(exe).ok())
            .and_then(|meta| meta.modified().ok())
            .map(|time| format!("{time:?}"))
            .unwrap_or_default();
        let signature = buildcache::signature(&cmd, &[&program]);
        let mut outputs: Vec<&Path> = vec![&step, &emitted];
        outputs.extend(objects.iter().map(PathBuf::as_path));
        outputs.extend(emitted_module.as_deref());
        outputs.extend(values.iter().map(PathBuf::as_path));
        if !self.cache.borrow_mut().is_fresh(&signature, &outputs) {
            self.cache.borrow_mut().forget(&step);
            // A whole-module compile writes every file again; a file-by-file
            // one keeps what the sources it leaves alone wrote.
            if whole {
                for file in &deps {
                    let _ = std::fs::remove_file(file);
                }
            }
            let compiled_by = dir.join(format!("{module_name}.program"));
            if !whole && std::fs::read_to_string(&compiled_by).ok().as_deref() != Some(&program) {
                for file in [record.with_extension("priors"), record.clone()] {
                    let _ = std::fs::remove_file(file);
                }
            }
            tracing::debug!("compiling {} Swift sources", swift.len());
            run(&mut cmd, "swiftc")?;
            if !whole {
                buildcache::write_if_changed(&compiled_by, program.as_bytes())?;
            }
            self.record_dependency_files(&step, signature, &deps, &also);
        }
        self.publish_swift_header(&emitted, &header)?;
        if let (Some(emitted), Some(module)) = (&emitted_module, module) {
            publish_swift_module(emitted, module)?;
        }
        Ok(SwiftOutputs {
            objects,
            const_values: values,
        })
    }

    /// The header swiftc emitted, where the target's Objective-C sources
    /// include it, each copy written only when its text changed.
    fn publish_swift_header(&self, emitted: &Path, header: &Path) -> Result<()> {
        let text = std::fs::read(emitted)?;
        buildcache::write_if_changed(header, &text)?;
        // A framework's own Objective-C sources include the generated header
        // by its module name, `<Module/Module-Swift.h>`, which Xcode's
        // headermap answers. The module directory of the project headers
        // carries it beside the public headers, and a bare include of the
        // generated header keeps answering from `DerivedSources`.
        let generated = self.work.join("ProjectHeaders").join(self.swift_module());
        std::fs::create_dir_all(&generated)?;
        buildcache::write_if_changed(
            &generated.join(header.file_name().unwrap_or_default()),
            &text,
        )?;
        Ok(())
    }

    /// Link a target that has no Swift, through clang: the objects, the
    /// frameworks and the libraries, on the SDK's own runtime.
    fn link_c(
        &self,
        objects: &[PathBuf],
        links: &[Link],
        binary: &Path,
        install_name: Option<&str>,
    ) -> Result<()> {
        check_files(links)?;
        let mut cmd = Command::new(&self.tools.clang);
        cmd.env_remove("SDKROOT");
        cmd.arg("-target").arg(&self.triple);
        cmd.arg("-isysroot").arg(&self.sdk.sdk);
        // A framework's binary is a dynamic library, named by the install
        // name the programs that link it carry. `-dynamic` is the driver's
        // word for a dynamic *executable*, which the linker enters at `_main`
        // and so refuses for a framework whose objects name no main at all;
        // `-dynamiclib` is the dylib the product type asks for, the way
        // swiftc's link of the same product passes `-emit-library`.
        if let Some(name) = install_name {
            cmd.arg("-dynamiclib");
            cmd.arg("-Xlinker")
                .arg("-install_name")
                .arg("-Xlinker")
                .arg(name);
        }
        if let Some(ld) = &self.sdk.linker {
            cmd.arg(format!("-fuse-ld={}", ld.display()));
        }
        // Apple's ld64 takes the flags of its own release, and the driver
        // writes them by the version it is told.
        if let Some(version) = &self.sdk.linker_version {
            cmd.arg(format!("-mlinker-version={version}"));
        }
        for path in &self.sdk.libraries {
            cmd.arg("-L").arg(path);
        }
        // A Swift object in an Objective-C link autolinks the toolchain's
        // compatibility libraries; ld64 reads them from the toolchain's
        // Swift runtime for the device triple, beside the resource
        // directory, not in the SDK's usr/lib.
        let compat = self.sdk.swift_resources.join("iphoneos");
        if compat.is_dir() {
            cmd.arg("-L").arg(compat);
        }
        for dir in self.framework_paths() {
            cmd.arg("-F").arg(dir);
        }
        cmd.args(objects);
        // The package's objects come after the target's own: they carry the
        // code its dylibs would have exported.
        cmd.args(&self.pkgs.objects);
        // A package's static products link by path; its dynamic ones by name,
        // from the directory they were built in.
        cmd.args(&self.pkgs.archives);
        for dir in &self.pkgs.lib_dirs {
            cmd.arg("-L").arg(dir);
        }
        for name in &self.pkgs.libs {
            cmd.arg("-l").arg(name);
        }
        for dir in &self.pkgs.framework_dirs {
            cmd.arg("-F").arg(dir);
        }
        for framework in &self.pkgs.frameworks {
            cmd.arg("-framework")
                .arg(framework.file_stem().unwrap_or_default());
        }
        if !self.pkgs.dylibs.is_empty() || !self.pkgs.frameworks.is_empty() {
            cmd.arg("-Xlinker")
                .arg("-rpath")
                .arg("-Xlinker")
                .arg("@executable_path/Frameworks");
        }
        // The driver knows `-l`, `-F` and `-framework`; linker-only words are
        // passed straight through, the way Xcode hands `OTHER_LDFLAGS` over.
        for flag in self.settings.other_ld_flags() {
            cmd.arg(flag);
        }
        self.link_flags(links, &mut cmd)?;
        for path in self.settings.runpath_search_paths() {
            cmd.arg("-Xlinker").arg("-rpath").arg("-Xlinker").arg(path);
        }
        // The platform's compiler-rt, as clang's driver ends a link with it.
        // clang's own resource directory carries no `lib/darwin` on Linux, and
        // the thunks a source's `@available` branch calls live in it, so the
        // toolchain bundle's copy is linked as an ordinary input file.
        if let Some(runtime) = &self.sdk.runtime {
            cmd.arg(runtime);
        }
        // The Release link dead-strips, as Xcode's Release setting says, and
        // the linker tolerates the duplicates the strip removes: two Rust
        // archives in one binary each carry `rust_eh_personality`, and
        // Xcode's linker checks them after the strip.
        if self.configuration.as_deref() == Some("Release") {
            cmd.arg("-Xlinker").arg("-dead_strip");
            // ld64.lld's own word; Apple's ld64 already lets them coexist.
            if self.sdk.linker_version.is_none() {
                cmd.arg("-Xlinker").arg("--dead-strip-duplicates");
            }
        }
        self.product_type_flags(&mut cmd);
        cmd.arg("-o").arg(binary);
        // The Rust archives this target links each define the unwinding
        // stub, and Xcode's linker lets the copies coexist. ld64.lld does
        // not, so every carrier after the first keeps its copy under a
        // private name.
        let cmd = self.rust_eh_personality_hygiene(cmd)?;
        self.run_link(cmd, binary, "clang (link)")
    }

    /// Archive objects into a static library, with the toolset's librarian.
    /// Run a link, unless the one that wrote `binary` read what it would
    /// read now. The linker lists what it read, and the paths it searched
    /// and found nothing at, in its dependency info, as Xcode has it do.
    fn run_link(&self, mut cmd: Command, binary: &Path, what: &str) -> Result<()> {
        let info = self.work.join("Link").join(format!(
            "{}.dependency_info",
            binary.file_name().unwrap_or_default().to_string_lossy()
        ));
        std::fs::create_dir_all(info.parent().unwrap_or(self.work))?;
        cmd.arg("-Xlinker")
            .arg("-dependency_info")
            .arg("-Xlinker")
            .arg(&info);
        let signature = buildcache::signature(&cmd, &[]);
        if self.cache.borrow_mut().is_fresh(&signature, &[binary]) {
            return Ok(());
        }
        self.cache.borrow_mut().forget(binary);
        let _ = std::fs::remove_file(&info);
        tracing::debug!("linking {}", binary.display());
        run(&mut cmd, what)?;
        if let Ok(bytes) = std::fs::read(&info) {
            let inputs = buildcache::linker_dependencies(&bytes);
            self.cache.borrow_mut().record(binary, signature, inputs);
        }
        Ok(())
    }

    fn archive(&self, objects: &[PathBuf], out: &Path) -> Result<()> {
        let Some(librarian) = &self.sdk.librarian else {
            return Err(Error::msg(
                "the SDK bundle names no librarian; rebuild it with this version of xtool",
            ));
        };
        // The librarian opens the archive it writes; the products folder for
        // this target's configuration has to exist first, the way every other
        // step's output folder is made before its tool runs.
        if let Some(dir) = out.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut cmd = Command::new(librarian);
        cmd.arg("-static").arg("-o").arg(out).args(objects);
        let signature = buildcache::signature(&cmd, &[]);
        if self.cache.borrow_mut().is_fresh(&signature, &[out]) {
            return Ok(());
        }
        self.cache.borrow_mut().forget(out);
        // The toolset's librarian adds to an archive that is there, and an
        // object the target no longer builds - the whole-module object a
        // file-by-file compile replaced - would stay in it beside its
        // successors. Xcode's libtool writes the archive anew.
        match std::fs::remove_file(out) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        tracing::debug!("archiving {} objects", objects.len());
        run(&mut cmd, "librarian")?;
        self.cache
            .borrow_mut()
            .record(out, signature, objects.iter().cloned());
        Ok(())
    }

    /// What the product type adds to a link that no build setting says.
    ///
    /// An app extension has no `main`: the system starts it at Foundation's
    /// `NSExtensionMain`, and a binary loaded into somebody else's process is
    /// marked as safe to load there. Xcode's app-extension product type passes
    /// both, and one app's extension - which links two archives and names not
    /// one framework - is entered nowhere else.
    fn product_type_flags(&self, cmd: &mut Command) {
        if self.kind == TargetKind::AppExtension {
            cmd.arg("-Xlinker")
                .arg("-e")
                .arg("-Xlinker")
                .arg("_NSExtensionMain");
        }
        if self.extension_api_only() {
            cmd.arg("-Xlinker").arg("-application_extension");
        }
    }

    /// Whether the target is built to load in an app extension's process:
    /// `APPLICATION_EXTENSION_API_ONLY`, which Xcode's app-extension product
    /// type turns on and a framework an extension links - SignalServiceKit -
    /// sets itself. Its compiles and its link then hold it to the API an
    /// extension may use, the way Xcode's do.
    fn extension_api_only(&self) -> bool {
        self.settings.flag(
            "APPLICATION_EXTENSION_API_ONLY",
            self.kind == TargetKind::AppExtension,
        )
    }

    /// What the frameworks phase links, as linker arguments.
    fn link_flags(&self, links: &[Link], cmd: &mut Command) -> Result<()> {
        // A framework's binary autolinks the frameworks its own code links —
        // ServiceKit carries `-framework MediaRTC` — and the link
        // reads those names from the directories the producer's settings
        // name, which the extension's own settings inherit nowhere.
        for dir in &self.dep_framework_paths {
            cmd.arg("-F").arg(dir);
        }
        for link in links {
            match link {
                Link::Framework { name, weak } => {
                    cmd.arg("-Xlinker")
                        .arg(if *weak {
                            "-weak_framework"
                        } else {
                            "-framework"
                        })
                        .arg("-Xlinker")
                        .arg(name);
                }
                // A library on disk is a linker input, by path. A `.tbd` stub
                // is a linker input too, and names the symbols it stands for.
                Link::StaticLibrary(path) | Link::Dylib(path) => {
                    cmd.arg(path);
                }
                // The catalog is validated as it is read. A link that names
                // a catalog with no iOS device slice for this architecture
                // fails the build naming the catalog and what it carries,
                // rather than leaving the link to fail later on a missing
                // framework.
                Link::XcFramework(path) => {
                    let (dir, library) = xcframework_library(path, &self.arch)?;
                    if library.extension().is_some_and(|e| e == "framework") {
                        let name = library.file_stem().unwrap_or_default();
                        cmd.arg("-F").arg(dir);
                        cmd.arg("-Xlinker")
                            .arg("-framework")
                            .arg("-Xlinker")
                            .arg(name);
                    } else {
                        // A library slice links its library, as Xcode links
                        // the copy ProcessXCFramework makes of it: MeloNX's
                        // libSPIRV.xcframework carries `libSPIRV.a`.
                        cmd.arg(library);
                    }
                }
                // A product of a Swift package is linked by the flags the
                // package's build handed the job, not by a path the project
                // names.
                Link::Package { .. } => {}
            }
        }
        Ok(())
    }

    /// The directories that answer a bare `#include "Name.h"`: what a build
    /// rule generated, and the project's own headers. Xcode answers both from
    /// a headermap, and no search path of the target says they exist.
    fn header_dirs(&self) -> Vec<PathBuf> {
        ["Generated", "DerivedSources", "ProjectHeaders"]
            .into_iter()
            .map(|dir| self.work.join(dir))
            .filter(|dir| dir.is_dir())
            .collect()
    }

    /// The framework directories a compile or link searches, in the order it
    /// searches them: the target's `FRAMEWORK_SEARCH_PATHS`, the directories
    /// the frameworks it links name through their own producers, the target's
    /// own build directory - where the bundle its Headers phase wrote answers
    /// `#include <Name/Header.h>`, the layout CocoaPods gives each pod, whose
    /// sources read their own module that way - and the build's products
    /// directory, where every framework this build produced rests.
    fn framework_paths(&self) -> Vec<PathBuf> {
        let mut out = self.search(self.settings.framework_search_paths());
        out.extend(self.dep_framework_paths.iter().cloned());
        out.extend(self.settings.built_products().map(PathBuf::from));
        out.push(self.products.to_path_buf());
        out
    }

    /// A search-path setting made absolute: Xcode reads a relative entry
    /// against `SRCROOT`.
    fn search(&self, words: Vec<String>) -> Vec<PathBuf> {
        words
            .into_iter()
            .map(|word| {
                let path = Path::new(&word);
                if path.is_absolute() {
                    path.to_path_buf()
                } else {
                    pbxproj::normalize(&self.settings.src_root().join(path))
                }
            })
            .collect()
    }

    /// Whether the build's debug info format wants symbols in the binary.
    fn debug_info(&self) -> bool {
        self.settings
            .debug_info_format()
            .is_some_and(|f| f.starts_with("dwarf"))
    }
}

/// The variables a build rule's script reads: the file it was matched for, and
/// the outputs it promises. Xcode names them to the script, not to the shell.
fn rule_env(input: &Path, dir: &Path, outputs: &[String]) -> Vec<(String, String)> {
    let mut env = vec![
        (
            "DERIVED_FILE_DIR".to_owned(),
            dir.to_string_lossy().into_owned(),
        ),
        (
            "SCRIPT_INPUT_FILE".to_owned(),
            input.to_string_lossy().into_owned(),
        ),
        ("SCRIPT_INPUT_FILE_COUNT".to_owned(), "1".to_owned()),
    ];
    for (index, output) in outputs.iter().enumerate() {
        env.push((format!("SCRIPT_OUTPUT_FILE_{index}"), output.clone()));
    }
    env.push(("SCRIPT_OUTPUT_FILES".to_owned(), outputs.join(" ")));
    env.push((
        "SCRIPT_OUTPUT_FILE_COUNT".to_owned(),
        outputs.len().to_string(),
    ));
    env
}

/// The variables a script phase's files reach the script by: Xcode expands
/// each path the phase names, numbers it, and the script reads it by name.
/// CocoaPods' RTCCore pod checks its prebuild cache through
/// `SCRIPT_INPUT_FILE_0` and `SCRIPT_INPUT_FILE_1`, and writes its checksum
/// to `SCRIPT_OUTPUT_FILE_0` under `DERIVED_FILE_DIR`.
/// A script phase, as a target lists it.
struct ScriptPhase<'p> {
    name: &'p str,
    script: &'p str,
    input_files: &'p [String],
    output_files: &'p [String],
    always_out_of_date: bool,
}

impl<'p> ScriptPhase<'p> {
    fn of(phase: &'p Phase) -> Option<ScriptPhase<'p>> {
        match phase {
            Phase::ShellScript {
                name,
                script,
                input_files,
                output_files,
                always_out_of_date,
            } => Some(ScriptPhase {
                name,
                script,
                input_files,
                output_files,
                always_out_of_date: *always_out_of_date,
            }),
            _ => None,
        }
    }
}

/// The files a script phase, or a build rule, says it reads and writes:
/// the dependencies Xcode decides whether it runs by.
struct ScriptDeps {
    inputs: Vec<PathBuf>,
    outputs: Vec<PathBuf>,
}

impl ScriptDeps {
    /// The phase's files, as its environment names them, spelled from the
    /// source root the script runs in.
    fn from_env(env: &[(String, String)], root: &Path) -> ScriptDeps {
        let files = |prefix: &str| -> Vec<PathBuf> {
            env.iter()
                .filter(|(key, _)| {
                    key.strip_prefix(prefix)
                        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
                })
                .filter(|(_, value)| !value.is_empty())
                .map(|(_, value)| root.join(value))
                .collect()
        };
        ScriptDeps {
            inputs: files("SCRIPT_INPUT_FILE_"),
            outputs: files("SCRIPT_OUTPUT_FILE_"),
        }
    }
}

fn script_phase_env(
    settings: &Settings,
    derived: &Path,
    inputs: &[String],
    outputs: &[String],
    known: &BTreeMap<String, String>,
) -> Vec<(String, String)> {
    let derived = derived.to_string_lossy().into_owned();
    // `DERIVED_FILE_DIR` is not a setting, and neither are the folders of
    // the bundle the script writes into; the expander drops names it does
    // not know, so those references are rewritten before the rest expands.
    let expand = |path: &str| {
        let mut path = path.replace("$(DERIVED_FILE_DIR)", &derived);
        for (name, value) in known {
            if path.contains(name.as_str()) {
                path = path
                    .replace(&format!("$({name})"), value)
                    .replace(&format!("${{{name}}}"), value);
            }
        }
        settings.expand(&path, 0)
    };
    let mut env = Vec::new();
    for (index, path) in inputs.iter().enumerate() {
        env.push((format!("SCRIPT_INPUT_FILE_{index}"), expand(path)));
    }
    env.push((
        "SCRIPT_INPUT_FILE_COUNT".to_owned(),
        inputs.len().to_string(),
    ));
    for (index, path) in outputs.iter().enumerate() {
        env.push((format!("SCRIPT_OUTPUT_FILE_{index}"), expand(path)));
    }
    env.push((
        "SCRIPT_OUTPUT_FILE_COUNT".to_owned(),
        outputs.len().to_string(),
    ));
    env
}

/// Resolve this build's target-aware tools before falling back to the host
/// toolchain. --find and direct execution must resolve to the same program.
fn xcrun_shim(sdk: &Path, version: &str, toolchain: &Path, shims: &Path) -> String {
    format!(
        r#"#!/bin/sh
SDK={sdk}
BIN={bin}
SHIMS={shims}
find_tool() {{
  if [ "$1" != xcrun ] && [ -x "$SHIMS/$1" ]; then
    printf '%s\n' "$SHIMS/$1"
  elif [ -x "$BIN/$1" ]; then
    printf '%s\n' "$BIN/$1"
  else
    printf 'xcrun: tool not found: %s\n' "$1" >&2
    return 1
  fi
}}
while [ $# -gt 0 ]; do
  case "$1" in
    --show-sdk-path|--show-sdk-platform-path) printf '%s\n' "$SDK"; exit 0;;
    --show-sdk-version) printf '%s\n' {version}; exit 0;;
    -f|--find)
      [ $# -gt 1 ] || {{ echo 'xcrun: --find needs a tool name' >&2; exit 1; }}
      find_tool "$2"; exit $?;;
    --sdk|--toolchain|--developer-dir)
      [ $# -gt 1 ] || {{ echo 'xcrun: missing option value' >&2; exit 1; }}
      shift 2;;
    --sdk=*) shift;;
    --) shift; break;;
    -*) shift;;
    *) break;;
  esac
done
[ $# -gt 0 ] || {{ echo 'xcrun: no tool named' >&2; exit 1; }}
tool=$(find_tool "$1") || exit $?
shift
exec "$tool" "$@"
"#,
        sdk = quote(sdk),
        version = quote(Path::new(version)),
        bin = quote(toolchain),
        shims = quote(shims)
    )
}

/// A script's absolute macOS tool paths rewritten for this host: Xcode
/// carries its tools under `/usr/bin` and `/usr/libexec`, and a project's
/// script phase names them there — the build-number phase reads and writes
/// its Info.plist through `/usr/libexec/PlistBuddy`. Linux has no file at
/// those paths; the build's shim directory carries its own of each name, and
/// answers the script's.
fn host_tool_paths(script: &str, bin: &Path) -> String {
    let mut text = script.to_owned();
    let mut names: Vec<String> = std::fs::read_dir(bin)
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok())
                .filter_map(|entry| entry.file_name().to_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    // The longest name first: `/usr/bin/clang++` before `/usr/bin/clang`.
    names.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    for name in names {
        let quoted = format!("'{}'", bin.join(&name).display());
        for dir in ["/usr/bin/", "/usr/libexec/"] {
            text = text.replace(&format!("{dir}{name}"), &quoted);
        }
    }
    text
}

/// Whether any of a target's Swift sources imports App Intents - plainly,
/// with an access level, or `@_exported`.
fn imports_app_intents(sources: &[PathBuf]) -> bool {
    sources.iter().any(|source| {
        std::fs::read_to_string(source)
            .is_ok_and(|text| swift_imports(&text).iter().any(|m| m == "AppIntents"))
    })
}

/// The version of the platform an SDK sits in, `27.1` for
/// `iPhoneOS.platform/Developer/SDKs/iPhoneOS27.1.sdk`: what a bundle's App
/// Intents metadata names as the tools it was built with.
fn platform_version(sdk: &Path) -> Option<String> {
    let platform = sdk.parent()?.parent()?.parent()?;
    let plist = plist::Value::from_file(platform.join("Info.plist")).ok()?;
    plist
        .as_dictionary()?
        .get("CFBundleVersion")?
        .as_string()
        .map(str::to_owned)
}

/// A script's paths spelled the way the filesystem carries them. Xcode runs
/// scripts on macOS, whose filesystem is case-insensitive: VLC's strings
/// phase runs `python3 Buildsystem/tools/update_strings.py` years after the
/// tree renamed the folder `Tools`, and macOS answers it. Linux answers "no
/// such file". Each word of the script that names a path - from the script's
/// directory, from `/`, or from a `$VAR`/`${VAR}` the script's environment
/// answers - is walked one component at a time, and a component the
/// filesystem carries only in another case takes the filesystem's spelling.
/// A component no spelling answers - a file the script is to create - ends
/// the walk, and the rest of the word stands as written.
fn case_paths(script: &str, root: &Path, env: &BTreeMap<String, String>) -> String {
    let is_break = |c: char| c.is_whitespace() || "\"'`;|&<>()=".contains(c);
    let mut out = String::with_capacity(script.len());
    let mut rest = script;
    while let Some(start) = rest.find(|c: char| !is_break(c)) {
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        let end = rest.find(is_break).unwrap_or(rest.len());
        let word = &rest[..end];
        out.push_str(&case_path_word(word, root, env).unwrap_or_else(|| word.to_owned()));
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

/// One word of a script with its path's components in the filesystem's
/// case, or `None` when the word names no path or names it as it stands.
fn case_path_word(word: &str, root: &Path, env: &BTreeMap<String, String>) -> Option<String> {
    let (prefix, base, literal) = if let Some(var) = word.strip_prefix('$') {
        let (name, after) = match var.strip_prefix('{') {
            Some(braced) => {
                let close = braced.find('}')?;
                (&braced[..close], &braced[close + 1..])
            }
            None => {
                let len = var
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .unwrap_or(var.len());
                (&var[..len], &var[len..])
            }
        };
        let literal = after.strip_prefix('/')?;
        let base = PathBuf::from(env.get(name)?);
        (&word[..word.len() - literal.len()], base, literal)
    } else if let Some(literal) = word.strip_prefix('/') {
        ("/", PathBuf::from("/"), literal)
    } else if word.contains('/') && !word.starts_with('~') && !word.contains("://") {
        ("", root.to_path_buf(), word)
    } else {
        return None;
    };
    // The part of the word the filesystem can answer: up to a variable, a
    // glob or an escape the shell expands.
    let cut = literal
        .find(|c: char| "$*?[\\".contains(c))
        .unwrap_or(literal.len());
    let (literal, tail) = literal.split_at(cut);
    let mut dir = base;
    let mut changed = false;
    let mut parts: Vec<String> = Vec::new();
    let mut components = literal.split('/');
    for part in components.by_ref() {
        if part.is_empty() || part == "." || part == ".." {
            dir.push(part);
            parts.push(part.to_owned());
            continue;
        }
        let Some(name) = crate::paths::name_on_disk(&dir, part) else {
            parts.push(part.to_owned());
            break;
        };
        changed |= name != part;
        dir.push(&name);
        parts.push(name);
    }
    parts.extend(components.map(str::to_owned));
    changed.then(|| format!("{prefix}{}{tail}", parts.join("/")))
}

/// The host linker cannot link Mach-O, so name the SDK linker on link jobs.
/// Compile-only probes must not receive -fuse-ld under -Werror.
fn clang_shim(
    compiler: &Path,
    triple: &str,
    sdk: &Path,
    linker: Option<&Path>,
    mac_sdk: Option<&Path>,
) -> String {
    let base = format!(
        "{} -target {triple} -isysroot {}",
        quote(compiler),
        quote(sdk)
    );
    // The host rule, first: a macOS `SDKROOT` with no toolchain file is the
    // script's own host build - `env -i` drops the file the iOS build
    // carries - so the arguments reach the toolchain's clang unchanged.
    let host = match mac_sdk {
        Some(mac) => format!(
            "case \"${{SDKROOT:-}}\" in\n  {}*) if [ -z \"${{CMAKE_TOOLCHAIN_FILE:-}}\" ]; then exec {} \"$@\"; fi ;;\nesac\n",
            quote(mac),
            quote(compiler)
        ),
        None => String::new(),
    };
    match linker {
        Some(linker) => format!(
            r#"#!/bin/sh
{host}for argument in "$@"; do
  case "$argument" in
    -c|-E|-S|-M|-MM|-fsyntax-only|--print-search-dirs|'-###') compile=1; break;;
  esac
done
if [ -n "${{compile:-}}" ]; then
  exec {base} "$@"
fi
exec {base} -fuse-ld={linker} "$@"
"#,
            base = base,
            linker = quote(linker),
        ),
        None => format!("#!/bin/sh\n{host}exec {base} \"$@\"\n"),
    }
}

/// CMake's toolchain file for a script's iOS build. On macOS, CMake is
/// native to the platform a script builds, so a project's Apple branches —
/// hermes' Intl implementation, boost-context's asm selection — answer for
/// the device. Here the host is Linux, and CMake configures for the host:
/// it compiles boost's x86_64 sysv_elf asm for iOS and hermes' host ICU
/// implementation, whose headers no Apple SDK carries. The file names the
/// device, so CMake configures a cross build: the probes compile without
/// running, and the SDK's own headers answer the compiles. A script that
/// isolates its host-tool build with `env -i` — a JavaScript engine's pod
/// script builds `hermesc` that way — drops this name and compiles for the
/// machine, as Xcode's scripts build a host tool with the host's compiler.
fn cmake_toolchain(arch: &str, sdk: &Path, clang: &Path, cxx: &Path) -> String {
    format!(
        "set(CMAKE_SYSTEM_NAME iOS)\n\
         set(CMAKE_SYSTEM_PROCESSOR {arch})\n\
         set(CMAKE_OSX_SYSROOT {})\n\
         set(CMAKE_OSX_ARCHITECTURES {arch})\n\
         set(CMAKE_C_COMPILER {})\n\
         set(CMAKE_CXX_COMPILER {})\n\
         set(CMAKE_TRY_COMPILE_TARGET_TYPE STATIC_LIBRARY)\n",
        quote(sdk),
        quote(clang),
        quote(cxx)
    )
}

/// The `swift` a script runs: the toolchain's driver, with the build's
/// SDKROOT dropped. A script runs in the build's own environment, where
/// SDKROOT names the SDK, and a `swift` under it hands that sysroot to
/// the host compiles of a SwiftPM package's manifest and plugin tools:
/// the iOS SDK's headers answer "architecture not supported" to an x86
/// compile, and the manifest's C module dies with them (measured on a
/// SwiftLint phase that pins SDKROOT to `xcrun --show-sdk-path` itself).
/// The driver answers for the host without it, and SDKROOT stays with
/// the scripts that read it.
fn swift_shim(toolchain: &Path) -> String {
    let swift = quote(&toolchain.join("swift"));
    format!("#!/bin/sh\nunset SDKROOT\nexec {swift} \"$@\"\n")
}

/// Quote a path for a shell script written by this build.
fn quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', r"'\''"))
}

/// Write a script and make it executable.
fn write_script(path: &Path, text: &str) -> Result<()> {
    buildcache::write_if_changed(path, text.as_bytes())
        .map_err(|e| Error::msg(format!("cannot write {}: {e}", path.display())))?;
    let mode = std::fs::metadata(path)?.permissions().mode() | 0o555;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    Ok(())
}

/// The device families a build targets, as ibtool names them:
/// `TARGETED_DEVICE_FAMILY`'s numbers - 1 iPhone, 2 iPad, 3 Apple TV,
/// 4 Car Play, 7 vision. Xcode's projects carry "1,2" for an iPhone and
/// iPad app, and that pair is the default when the key is absent.
fn target_devices(families: &str) -> Vec<String> {
    families
        .split(',')
        .filter_map(|family| match family.trim() {
            "1" => Some("iphone"),
            "2" => Some("ipad"),
            "3" => Some("appleTV"),
            "4" => Some("carPlay"),
            "7" => Some("vision"),
            _ => None,
        })
        .map(str::to_owned)
        .collect()
}

/// A storyboard or XIB, which needs `ibtool`.
fn is_storyboard(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("storyboard") | Some("xib")
    )
}

/// Whether a framework bundle's binary is a dynamic library: a Mach-O
/// `MH_DYLIB`, or a universal binary whose first slice is one. A static
/// framework's binary is an archive, which only the link reads.
fn is_dynamic_framework(framework: &Path) -> bool {
    let stem = framework.file_stem().unwrap_or_default();
    let Ok(bytes) = std::fs::read(framework.join(stem)) else {
        return false;
    };
    let word = |at: usize, big: bool| {
        bytes.get(at..at + 4).map(|b| {
            let b: [u8; 4] = b.try_into().unwrap();
            if big {
                u32::from_be_bytes(b)
            } else {
                u32::from_le_bytes(b)
            }
        })
    };
    let header = match word(0, true) {
        // A universal binary: its first slice's offset, big-endian.
        Some(0xcafe_babe) => word(16, true).unwrap_or(0) as usize,
        _ => 0,
    };
    matches!(word(header, false), Some(0xfeed_facf | 0xfeed_face))
        && word(header + 12, false) == Some(6)
}

/// Write a property list, unless the file already holds it.
fn write_plist(path: &Path, dict: Dictionary) -> Result<()> {
    let bytes = crate::plistx::encode_xml(&Value::Dictionary(dict))?;
    buildcache::write_if_changed(path, &bytes)
        .map_err(|e| Error::msg(format!("cannot write {}: {e}", path.display())))?;
    Ok(())
}

/// Copy a file, or a whole directory tree, into `dir` under its own name.
fn copy_into(from: &Path, dir: &Path) -> Result<()> {
    let to = dir.join(from.file_name().unwrap_or_default());
    if from.is_dir() {
        copy_tree(from, &to)
    } else {
        buildcache::copy_if_changed(from, &to)
            .map(|_| ())
            .map_err(|e| {
                Error::msg(format!(
                    "cannot copy {} to {}: {e}",
                    from.display(),
                    to.display()
                ))
            })
    }
}

/// Publish one header into a framework bundle. The bundle carries a *link* to
/// the source, not a copy: a source that reads the header twice - once by its
/// bare name, answered by the project's own headers, once as
/// `<Module/Name.h>`, answered here - is one file to clang, which merges the
/// includes of one inode, and its `NS_INLINE` functions are defined once. A
/// copy is a second file by that measure, and defines them twice.
fn publish_header(path: &Path, into: &Path) -> Result<()> {
    match std::fs::symlink_metadata(into) {
        Ok(meta) if meta.file_type().is_symlink() => {
            if std::fs::read_link(into).ok().as_deref() == Some(path) {
                return Ok(());
            }
            std::fs::remove_file(into)?;
        }
        Ok(_) => std::fs::remove_file(into)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    std::os::unix::fs::symlink(path, into).map_err(|e| {
        Error::msg(format!(
            "cannot publish {} as {}: {e}",
            path.display(),
            into.display()
        ))
    })
}

fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    copy_tree_except(from, to, &[])
}

/// Copy a directory tree, leaving out every entry, at any depth, named in
/// `except`, and removing one an earlier copy left at the destination.
fn copy_tree_except(from: &Path, to: &Path, except: &[&str]) -> Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)
        .map_err(|e| Error::msg(format!("cannot read {}: {e}", from.display())))?
        .flatten()
    {
        let path = entry.path();
        let dest = to.join(entry.file_name());
        if except.iter().any(|name| entry.file_name() == *name) {
            match std::fs::symlink_metadata(&dest) {
                Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(&dest)?,
                Ok(_) => std::fs::remove_file(&dest)?,
                Err(_) => {}
            }
            continue;
        }
        if path.is_dir() {
            copy_tree_except(&path, &dest, except)?;
        } else {
            buildcache::copy_if_changed(&path, &dest).map_err(|e| {
                Error::msg(format!(
                    "cannot copy {} to {}: {e}",
                    path.display(),
                    dest.display()
                ))
            })?;
        }
    }
    Ok(())
}

/// The module maps a package's sources carry. SwiftPM hands a C-family
/// target's module to its importer through one, and an app target's sources
/// read the same modules. A map inside a framework bundle answers through
/// that framework's own search path, not this list.
///
/// Only the package's source targets are read, as SwiftPM reads them: a map
/// elsewhere in the checkout is no module of the package. mobilecoin-swift
/// keeps `Vendor/libmobilecoin/include/module.modulemap` in no target, beside
/// its LibMobileCoin binary target, whose slice carries the module Xcode
/// reads; one compile given both defines LibMobileCoin twice. A package that
/// does not describe itself has its whole checkout read.
fn source_module_maps(root: &Path, describe: &serde_json::Value) -> Vec<PathBuf> {
    let mut maps = Vec::new();
    match describe["targets"].as_array() {
        Some(targets) => {
            for target in targets {
                if target["type"] == "binary" {
                    continue;
                }
                if let Some(path) = target["path"].as_str() {
                    collect_module_maps(&root.join(path), &mut maps);
                }
            }
        }
        None => collect_module_maps(root, &mut maps),
    }
    maps.sort();
    maps.dedup();
    maps
}

fn collect_module_maps(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        // A symlinked directory can point back into the tree that holds it:
        // one package's test directory links the repository's own root, and a walk
        // that follows it never ends, handing one compile an endless list of
        // include directories.
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            if !(name.starts_with('.')
                || name.ends_with(".framework")
                || name.ends_with(".xcframework")
                || name.ends_with(".build"))
            {
                collect_module_maps(&path, out);
            }
        } else if name == "module.modulemap" {
            out.push(path);
        }
    }
}

/// The C99 names of the targets `products` name in a `swift package
/// describe --type json` answer - the module names a native build gives its
/// `<Target>.build` directories - or, with no products named, those of every
/// library product.
fn product_roots(
    describe: &serde_json::Value,
    products: Option<&BTreeSet<String>>,
) -> BTreeSet<String> {
    let targets = describe["targets"].as_array().cloned().unwrap_or_default();
    describe["products"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|product| match products {
            Some(wanted) => product["name"].as_str().is_some_and(|n| wanted.contains(n)),
            None => product["type"].get("library").is_some(),
        })
        .flat_map(|product| product["targets"].as_array().cloned().unwrap_or_default())
        .filter_map(|name| {
            let target = targets.iter().find(|t| t["name"] == name)?;
            target["c99name"]
                .as_str()
                .or(target["name"].as_str())
                .map(str::to_owned)
        })
        .collect()
}

/// The targets a link takes from a native build's scratch: `roots` and every
/// target they depend on, by the dependency map the build's own
/// `description.json` keeps for each configuration. `None` - every target -
/// when the scratch keeps no map that names each root: a SwiftBuild scratch,
/// or a manifest that did not describe itself.
fn linked_targets(scratch: &Path, roots: &BTreeSet<String>) -> Option<BTreeSet<String>> {
    if roots.is_empty() {
        return None;
    }
    let mut map: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for config in std::fs::read_dir(scratch.join(toolchain::IOS_TRIPLE))
        .into_iter()
        .flatten()
        .flatten()
    {
        let Ok(text) = std::fs::read(config.path().join("description.json")) else {
            continue;
        };
        let Ok(description) = serde_json::from_slice::<serde_json::Value>(&text) else {
            continue;
        };
        let Some(dependencies) = description["targetDependencyMap"].as_object() else {
            continue;
        };
        for (target, list) in dependencies {
            map.entry(target.clone()).or_default().extend(
                list.as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|v| v.as_str().map(str::to_owned)),
            );
        }
    }
    if !roots.iter().all(|root| map.contains_key(root)) {
        return None;
    }
    let mut linked = BTreeSet::new();
    let mut pending: Vec<String> = roots.iter().cloned().collect();
    while let Some(target) = pending.pop() {
        if linked.insert(target.clone()) {
            pending.extend(map.get(&target).into_iter().flatten().cloned());
        }
    }
    Some(linked)
}

/// Let the same object built for two packages enter a link once. Its name
/// is its source file, and two modules can name a file the same, so the
/// module's build directory joins the key: a shared dependency leaves that
/// pair in every scratch that builds it, and the first path answers. The
/// debug info writes each scratch's paths into the object, so its bytes, and
/// its size, are not equal across scratches.
///
/// The module's directory is the nearest that ends in `.build`: SwiftBuild's
/// `<Target>-t.build` and the native build system's `<Target>.build` both.
/// Keyed by the file name alone, LibSignalClient's `Utils.swift.o` answered
/// for every package's `Utils.swift.o`, and its code left the link.
fn dedup_objects(objects: &mut Vec<PathBuf>) {
    objects.sort();
    let mut code: BTreeSet<(String, String)> = BTreeSet::new();
    objects.retain(|object| {
        let name = object
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let module = object
            .ancestors()
            .skip(1)
            .find_map(|dir| {
                let name = dir.file_name()?.to_string_lossy().into_owned();
                name.ends_with(".build").then_some(name)
            })
            .unwrap_or_default();
        code.insert((module, name))
    });
}

/// The objects under one directory, keyed by the `.build` directory that
/// names the target they were compiled for: the code a package's build made,
/// module by module.
fn collect_objects(dir: &Path, target: Option<&str>, out: &mut BTreeMap<String, Vec<PathBuf>>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        if path.is_dir() {
            // A test bundle's objects answer no product's link: the tests'
            // references - libcore's tests name `core_encrypt_base64` -
            // belong to no product. SwiftBuild names a manifest's test
            // target after the manifest spells it, and the test targets
            // carry the Tests suffix by SwiftPM's convention; the module
            // targets share the `-t` suffix, so the suffix alone cannot
            // answer: StoreSwift's code reaches the app's link nowhere
            // else, and a directory left by a previous build's test run
            // must not leak into this build's link. The native build
            // system names a test target's directory by the target's name
            // alone, so its suffix answers there.
            if name.ends_with("Tests-t.build") || name.ends_with("Tests.build") {
                continue;
            }
            // The directory that names a target owns the objects under it:
            // `Logging.build` is Logging's code, wherever it was built -
            // inside the Logging scratch, and inside paykit's, where
            // the dependency's build sits beside the package's own.
            let target = if name.ends_with(".build") {
                name.as_str()
            } else {
                target.unwrap_or(&name)
            };
            collect_objects(&path, Some(target), out);
        } else if path.extension().is_some_and(|ext| ext == "o") {
            // An object that names XCTest is a test's code: it asks the
            // runtime for a module no app's link carries, and the suffix
            // above answers only the targets a manifest names as tests.
            // A manifest can name a test's support target as it likes,
            // so the object's own bytes answer what it imports.
            if imports_xctest(&path) {
                continue;
            }
            out.entry(target.unwrap_or(&name).to_owned())
                .or_default()
                .push(path);
        }
    }
}

/// True when an object's bytes name the XCTest module: the autolink entry
/// a compile leaves for an import of it. A test's code is the only code
/// that asks for the module, and no product's link can answer the
/// reference - the undefined XCTest symbol, or a test helper's name
/// standing where a product's own definition should be.
fn imports_xctest(object: &Path) -> bool {
    let Ok(bytes) = std::fs::read(object) else {
        return false;
    };
    memchr::memmem::find(&bytes, b"XCTest").is_some()
}

/// One clang flag for the importer. swiftc's `-Xcc` carries a single argument,
/// so the value needs `-Xcc` too: passed bare it is a positional input, which
/// swiftc hands to the linker - and the linker tries to open the directory.
fn clang_flag(cmd: &mut Command, flag: &str, value: &Path) {
    cmd.arg("-Xcc").arg(flag).arg("-Xcc").arg(value);
}

/// Run one compiler and report its failure by name; diagnostics are its own.
fn run(cmd: &mut Command, what: &str) -> Result<()> {
    // The whole command line, for `RUST_LOG=debug`: a build that fails in a
    // compiler is diagnosed from the flags it was given, and nothing else
    // says what those were.
    tracing::debug!("{what}: {cmd:?}");
    let status = cmd
        .status()
        .map_err(|e| Error::msg(format!("cannot run {what}: {e}")))?;
    if !status.success() {
        return Err(Error::msg(format!("{what} failed: {status}")));
    }
    Ok(())
}

/// The frameworks the binary targets under `roots` carry, in a directory
/// of the package's scratch for its compiles to search, as Xcode's
/// products directory holds them for every compile of a build: AltSign's
/// CAltSign includes `<openssl/pem.h>` from the OpenSSL binary target
/// without depending on it, and SwiftPM searches a binary target's slice
/// only for the targets that do. Each is there under its own name and,
/// when that has capitals, in lowercase too: a Mac's case-insensitive disk
/// answers `openssl/pem.h` from `OpenSSL.framework`. None when no binary
/// target carries a framework.
fn package_frameworks(roots: &[&Path], scratch: &Path, arch: &str) -> Option<PathBuf> {
    let mut catalogs = Vec::new();
    for root in roots {
        find_xcframeworks_all(root, &mut catalogs);
    }
    let dir = scratch.join("xtool-frameworks");
    let mut any = false;
    for catalog in catalogs {
        let Ok((slice, name)) = xcframework_slice(&catalog, arch) else {
            continue;
        };
        let framework = slice.join(format!("{name}.framework"));
        if !framework.is_dir() {
            continue;
        }
        std::fs::create_dir_all(&dir).ok()?;
        let lower = name.to_lowercase();
        let names = if lower == name {
            vec![name]
        } else {
            vec![name, lower]
        };
        for name in names {
            let link = dir.join(format!("{name}.framework"));
            if std::fs::read_link(&link).ok().as_deref() != Some(framework.as_path()) {
                std::fs::remove_file(&link).ok();
                std::os::unix::fs::symlink(&framework, &link).ok()?;
            }
        }
        any = true;
    }
    any.then_some(dir)
}

/// Each linked xcframework's slice for this build, its framework copied
/// into the products directory, as Xcode's ProcessXCFramework copies it: a
/// compile's `#include <SDL2/SDL.h>` reads it there, through the products
/// directory every compile searches. A catalog without a slice for the
/// build is the link's to report.
fn process_xcframeworks(links: &[Link], settings: &Settings, arch: &str) -> Result<()> {
    let Some(products) = settings.built_products().map(PathBuf::from) else {
        return Ok(());
    };
    for link in links {
        let Link::XcFramework(path) = link else {
            continue;
        };
        let Ok((slice, name)) = xcframework_slice(path, arch) else {
            continue;
        };
        let framework = slice.join(format!("{name}.framework"));
        if framework.is_dir() {
            std::fs::create_dir_all(&products)?;
            copy_tree(&framework, &products.join(format!("{name}.framework")))?;
        }
    }
    Ok(())
}

/// A project links files its own build steps produce. A dependency built by
/// this build is there by the time the link runs; anything else that is missing
/// is named exactly.
fn check_files(links: &[Link]) -> Result<()> {
    let mut missing = Vec::new();
    for link in links {
        let present = match link {
            Link::StaticLibrary(path) | Link::Dylib(path) => Some((path, path.is_file())),
            Link::XcFramework(path) => Some((path, path.is_dir())),
            _ => None,
        };
        if let Some((path, false)) = present {
            missing.push(path.display().to_string());
        }
    }
    if missing.is_empty() {
        Ok(())
    } else {
        Err(Error::msg(format!(
            "linked files are missing: {}",
            missing.join(", ")
        )))
    }
}

/// The app keys an Info.plist gains from the build settings.
struct AppDefaults {
    bundle_id: String,
    executable: String,
    name: String,
    version: String,
    build: String,
    min_os: String,
    device_family: Vec<u32>,
}

fn app_defaults(settings: &Settings) -> Result<AppDefaults> {
    Ok(AppDefaults {
        bundle_id: settings
            .bundle_id()
            .ok_or_else(|| Error::msg("the target declares no PRODUCT_BUNDLE_IDENTIFIER"))?,
        executable: settings.executable_name(),
        name: settings.product_name(),
        version: settings
            .marketing_version()
            .unwrap_or_else(|| "1.0".to_owned()),
        build: settings
            .current_project_version()
            .unwrap_or_else(pack::build_number),
        min_os: settings.deployment_target(),
        device_family: settings
            .targeted_device_family()
            .iter()
            .flat_map(|word| word.split(','))
            .filter_map(|value| value.trim().parse().ok())
            .collect(),
    })
}

/// The bundle's Info.plist: the project's own plist with its `$(VAR)` settings
/// expanded, and the keys an iOS bundle needs filled in where the project left
/// them out. A project that generates its Info.plist starts from nothing.
pub fn app_info_plist(
    settings: &Settings,
    icon: Option<&str>,
    icon_file: Option<&str>,
) -> Result<Dictionary> {
    let mut plist = match settings.info_plist() {
        Some(path) => read_plist_file(&path)?,
        None => Dictionary::new(),
    };
    finish_plist(&mut plist, settings, icon, icon_file, PackageType::App)?;
    Ok(plist)
}

/// The entitlements a target's `CODE_SIGN_ENTITLEMENTS` file declares, its
/// `$(VAR)` settings expanded as Xcode's entitlements processing expands
/// them. `None` for a target that names no file.
pub fn target_entitlements(settings: &Settings) -> Result<Option<Dictionary>> {
    let Some(path) = settings.entitlements() else {
        return Ok(None);
    };
    let mut entitlements = read_plist_file(&path)?;
    expand_values(&mut entitlements, &|text| settings.expand(text, 0));
    Ok(Some(entitlements))
}

fn read_plist_file(path: &Path) -> Result<Dictionary> {
    plist::Value::from_file(path)
        .map_err(|e| Error::msg(format!("cannot read {}: {e}", path.display())))?
        .into_dictionary()
        .ok_or_else(|| Error::msg(format!("{} is not a plist", path.display())))
}

/// Complete a bundle's Info.plist: expand the project's `$(VAR)` settings, fill
/// the keys the project left out, and add the ones an iOS bundle needs.
fn finish_plist(
    d: &mut Dictionary,
    settings: &Settings,
    icon: Option<&str>,
    icon_file: Option<&str>,
    package: PackageType,
) -> Result<()> {
    expand_values(d, &|text| settings.expand(text, 0));
    // A resource bundle's plist names it and nothing more: it has no
    // executable to enter and runs on no device by itself.
    if package == PackageType::Bundle {
        let mut put = |key: &str, value: Value| {
            if !d.contains_key(key) {
                d.insert(key.to_owned(), value);
            }
        };
        if let Some(id) = settings.get("PRODUCT_BUNDLE_IDENTIFIER") {
            put("CFBundleIdentifier", Value::from(id.to_string()));
        }
        put("CFBundleName", Value::from(settings.product_name()));
        put("CFBundlePackageType", Value::from("BNDL"));
        return Ok(());
    }
    let defaults = app_defaults(settings)?;
    fill_app_defaults(d, &defaults, icon, icon_file);
    pack::fill_ios_defaults(
        d,
        &defaults.bundle_id,
        &defaults.executable,
        &defaults.min_os,
        &defaults.build,
        match package {
            PackageType::App => "APPL",
            PackageType::Extension => "XPC!",
            PackageType::Framework => "FMWK",
            PackageType::Bundle => "BNDL",
        },
    );
    Ok(())
}

/// Expand `$(VAR)` settings through every string of a plist, the way Xcode's
/// Info.plist processing does.
fn expand_values(d: &mut Dictionary, expand: &dyn Fn(&str) -> String) {
    for (_, value) in d.iter_mut() {
        expand_value(value, expand);
    }
}

fn expand_value(value: &mut Value, expand: &dyn Fn(&str) -> String) {
    match value {
        Value::String(text) => {
            let expanded = expand(text);
            *text = expanded;
        }
        Value::Array(items) => {
            for item in items {
                expand_value(item, expand);
            }
        }
        Value::Dictionary(inner) => {
            for (_, item) in inner.iter_mut() {
                expand_value(item, expand);
            }
        }
        _ => {}
    }
}

/// Fill in what an iOS bundle needs, leaving every key the project's own plist
/// set.
fn fill_app_defaults(
    d: &mut Dictionary,
    defaults: &AppDefaults,
    icon: Option<&str>,
    icon_file: Option<&str>,
) {
    set(d, "CFBundleExecutable", &defaults.executable);
    set(d, "CFBundleIdentifier", &defaults.bundle_id);
    // An app is named for its product, not for the executable's spelling.
    set(d, "CFBundleName", &defaults.name);
    set(d, "CFBundleDisplayName", &defaults.name);
    set(d, "CFBundleShortVersionString", &defaults.version);
    set(d, "CFBundleVersion", &defaults.build);
    set(d, "MinimumOSVersion", &defaults.min_os);
    if !defaults.device_family.is_empty() && !d.contains_key("UIDeviceFamily") {
        d.insert(
            "UIDeviceFamily".to_owned(),
            Value::from(
                defaults
                    .device_family
                    .iter()
                    .map(|family| Value::from(*family as i64))
                    .collect::<Vec<_>>(),
            ),
        );
    }
    // Required since iOS 14: an app with no launch screen is killed at boot.
    if !d.contains_key("UILaunchScreen") {
        d.insert("UILaunchScreen".to_owned(), dict_with(|_| {}));
    }
    if let (Some(name), Some(file)) = (icon, icon_file) {
        pack::icon_keys(d, name, file);
    }
}

/// Set a key the plist left out, or left empty: an expanded `$(VAR)` with no
/// value is a key the project did not really set.
fn set(d: &mut Dictionary, key: &str, value: &str) {
    let filled = d
        .get(key)
        .is_some_and(|v| v.as_string().is_some_and(|s| !s.is_empty()));
    if !filled {
        d.insert(key.to_owned(), Value::from(value));
    }
}

/// The directory a module map's umbrella header sits in: the headers the
/// map's module carries, which the workspace's sources include by name. A
/// path the map names is read from the map's own directory.
///
/// A map naming an umbrella the tree does not carry names no module the
/// checkout builds: MediaKit's template beside a binary xcframework names
/// `MediaKit.h`, and the framework bundle's own map answers that module from
/// `-F`. Handing the template to a compile makes clang build the module
/// from it, find no header, and fail - a map no build reads answers None.
fn umbrella_dir(map: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(map).ok()?;
    let base = map.parent()?;
    for line in text.lines() {
        let words: Vec<&str> = line.split_whitespace().collect();
        match words.as_slice() {
            ["umbrella", "header", path] | ["umbrella", path] => {
                let target = base.join(Path::new(path.trim_matches('"')));
                return match words.len() {
                    3 => target
                        .is_file()
                        .then(|| target.parent().map(Path::to_path_buf))
                        .flatten(),
                    _ => target.is_dir().then_some(target),
                };
            }
            _ => {}
        }
    }
    None
}

/// Whether a map declares an umbrella the tree does not carry. The template
/// beside a binary xcframework - MediaKit's - declares a module no checkout
/// can build, and clang reads a `-I` directory's module map as that
/// directory's own, so the template shadows the framework bundle's real
/// map. A map that declares no umbrella at all is header-style - DBSQLite
/// builds its module from `shim.h` beside the map, one pod's CoreOnly map
/// from `Kit.h` - and the headers ride in the checkout, so the tree
/// builds that module and the app that imports it reads it from there.
fn declares_missing_umbrella(map: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(map) else {
        return false;
    };
    let declared = text.lines().any(|line| {
        let words: Vec<&str> = line.split_whitespace().collect();
        matches!(
            words.as_slice(),
            ["umbrella", "header", _] | ["umbrella", _]
        )
    });
    declared && umbrella_dir(map).is_none()
}

/// The headers of one directory tree: what a module's umbrella carries.
fn headers_under(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            headers_under(&path, out);
        } else if path.extension().is_some_and(|e| e == "h") {
            out.push(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pbxproj::copy_destination;
    use crate::plistx::dict_of;

    #[test]
    fn an_automatic_product_builds_as_its_own_targets() {
        let describe = serde_json::json!({
            "products": [
                {"name": "LibSignalClient", "type": {"library": ["automatic"]},
                 "targets": ["LibSignalClient"]},
                {"name": "Dynamic", "type": {"library": ["dynamic"]}, "targets": ["Core"]},
                {"name": "Tool", "type": {"executable": null}, "targets": ["Tool"]},
                {"name": "Headers", "type": {"library": ["automatic"]}, "targets": ["SignalFfi"]},
            ],
            "targets": [
                {"name": "LibSignalClient", "type": "library"},
                {"name": "SignalFfi", "type": "system-target"},
                {"name": "Core", "type": "library"},
                {"name": "Tool", "type": "executable"},
            ],
        });
        // The automatic product names its target, so SwiftPM builds that
        // target's closure and not the package's plugins and their tools.
        assert_eq!(
            build_selectors(&describe, "LibSignalClient"),
            [("--target", "LibSignalClient".to_owned())]
        );
        assert_eq!(
            build_selectors(&describe, "Dynamic"),
            [("--product", "Dynamic".to_owned())]
        );
        assert_eq!(
            build_selectors(&describe, "Tool"),
            [("--product", "Tool".to_owned())]
        );
        // A product of a system library alone has nothing to build.
        assert!(build_selectors(&describe, "Headers").is_empty());
        // An unknown product goes to SwiftPM by name, which reports it.
        assert_eq!(
            build_selectors(&serde_json::Value::Null, "X"),
            [("--product", "X".to_owned())]
        );
    }

    #[test]
    fn an_automatic_product_is_its_targets_native_objects() {
        let describe = serde_json::json!({
            "products": [
                {"name": "MarqueeLabel", "targets": ["MarqueeLabel"]},
                {"name": "Kit", "targets": ["KitCore", "KitBinary"]},
                {"name": "Blob", "targets": ["KitBinary"]},
            ],
            "targets": [
                {"name": "MarqueeLabel", "c99name": "MarqueeLabel", "type": "library"},
                {"name": "KitCore", "c99name": "KitCore", "type": "library"},
                {"name": "KitBinary", "c99name": "KitBinary", "type": "binary"},
            ],
        });
        let dir = tempfile::tempdir().unwrap();
        assert!(!native_targets_built(&describe, dir.path(), "MarqueeLabel"));
        std::fs::create_dir(dir.path().join("MarqueeLabel.build")).unwrap();
        assert!(native_targets_built(&describe, dir.path(), "MarqueeLabel"));
        // A product's binary targets are its artifacts' business: its source
        // targets are what the native build writes.
        std::fs::create_dir(dir.path().join("KitCore.build")).unwrap();
        assert!(native_targets_built(&describe, dir.path(), "Kit"));
        assert!(!native_targets_built(&describe, dir.path(), "Blob"));
        assert!(!native_targets_built(&describe, dir.path(), "Missing"));
    }

    #[test]
    fn a_package_of_binary_targets_only_has_nothing_to_build() {
        let binary = serde_json::json!({"targets": [
            {"name": "VLCMediaLibraryKit", "type": "binary"},
        ]});
        assert!(all_binary_targets(&binary));
        let mixed = serde_json::json!({"targets": [
            {"name": "Core", "type": "binary"},
            {"name": "Wrapper", "type": "library"},
        ]});
        assert!(!all_binary_targets(&mixed), "a source target still builds");
        // An empty or unreadable manifest is left to the build, which names
        // the failure.
        assert!(!all_binary_targets(&serde_json::json!({"targets": []})));
        assert!(!all_binary_targets(&serde_json::Value::Null));
    }

    #[test]
    fn the_swift_shim_keeps_the_sdkroot_away_from_the_driver() {
        let shim = swift_shim(Path::new("/toolchain/bin"));
        assert!(shim.starts_with("#!/bin/sh"), "{shim}");
        assert!(shim.contains("unset SDKROOT"), "{shim}");
        assert!(
            shim.contains("exec '/toolchain/bin/swift' \"$@\""),
            "{shim}"
        );
    }

    #[test]
    fn an_xcodebuild_command_plans_a_project_build() {
        let plan = xcodebuild_plan(&[
            "-project".to_owned(),
            "App.xcodeproj".to_owned(),
            "-scheme".to_owned(),
            "App".to_owned(),
            "-configuration".to_owned(),
            "Release".to_owned(),
            "-sdk".to_owned(),
            "iphoneos".to_owned(),
            "-derivedDataPath".to_owned(),
            "/dd".to_owned(),
            "build".to_owned(),
        ])
        .expect("the command plans");
        assert_eq!(plan.project, Some(PathBuf::from("App.xcodeproj")));
        assert_eq!(plan.target.as_deref(), Some("App"));
        assert_eq!(plan.configuration.as_deref(), Some("Release"));
        assert_eq!(plan.out, PathBuf::from("/dd/Build/Products"));
        assert_eq!(
            plan.action,
            XcodebuildAction::Build {
                ipa: false,
                sign: false
            }
        );
    }

    #[test]
    fn an_xcodebuild_action_names_its_build() {
        assert_eq!(
            xcodebuild_plan(&["archive".to_owned()])
                .expect("archive")
                .action,
            XcodebuildAction::Build {
                ipa: true,
                sign: false
            }
        );
        assert_eq!(
            xcodebuild_plan(&["build".to_owned(), "-allowProvisioningUpdates".to_owned()])
                .expect("signed")
                .action,
            XcodebuildAction::Build {
                ipa: false,
                sign: true
            }
        );
        assert_eq!(
            xcodebuild_plan(&[
                "-project".to_owned(),
                "A.xcodeproj".to_owned(),
                "clean".to_owned()
            ])
            .expect("clean")
            .action,
            XcodebuildAction::Clean
        );
        assert_eq!(
            xcodebuild_plan(&["-list".to_owned()]).expect("list").action,
            XcodebuildAction::List
        );
    }

    #[test]
    fn what_xcodebuild_cannot_do_fails_by_name() {
        for args in [
            vec!["CODE_SIGNING_ALLOWED=NO".to_owned(), "build".to_owned()],
            vec!["-sdk".to_owned(), "iphonesimulator".to_owned()],
            vec!["-arch".to_owned(), "x86_64".to_owned()],
            vec!["test".to_owned()],
        ] {
            let error = xcodebuild_plan(&args).unwrap_err().to_string();
            assert!(error.starts_with("xcodebuild:"), "{error}");
        }
    }

    #[test]
    fn a_workspace_names_the_project_its_scheme_builds() {
        // `pod install` leaves the app's project in a workspace beside the
        // Pods project it generated, and the build script runs
        // `xcodebuild -workspace App.xcworkspace -scheme App`: the scheme
        // lives in the app, so the app's `.xcodeproj` is what opens.
        let root = tempfile::tempdir().unwrap();
        let app = root.path().join("App.xcodeproj");
        std::fs::create_dir_all(app.join("xcshareddata/xcschemes")).unwrap();
        std::fs::write(
            app.join("project.pbxproj"),
            r#"// !$*UTF8*$!
{ archiveVersion = 1; classes = {}; objectVersion = 50;
  objects = {
    AA01 = {isa = PBXProject; attributes = {}; buildConfigurationList = AA10; mainGroup = AA20; projectDirPath = ""; projectRoot = ""; targets = (AA02);};
    AA02 = {isa = PBXNativeTarget; buildPhases = (); dependencies = (); name = App; productName = App; productType = "com.apple.product-type.application";};
    AA10 = {isa = XCConfigurationList; buildConfigurations = (AA11); defaultConfigurationName = Release;};
    AA11 = {isa = XCBuildConfiguration; buildSettings = {}; name = Release;};
    AA20 = {isa = PBXGroup; children = (); sourceTree = "<group>";};
  }; rootObject = AA01; }
"#,
        )
        .unwrap();
        std::fs::write(app.join("xcshareddata/xcschemes/App.xcscheme"), "<Scheme/>").unwrap();
        let workspace = root.path().join("App.xcworkspace");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(
            workspace.join("contents.xcworkspacedata"),
            r#"<Workspace version = "1.0">
   <FileRef location = "group:App.xcodeproj"></FileRef>
   <FileRef location = "group:Pods/Pods.xcodeproj"></FileRef>
</Workspace>
"#,
        )
        .unwrap();
        let plan = xcodebuild_plan(&[
            "-workspace".to_owned(),
            workspace.display().to_string(),
            "-scheme".to_owned(),
            "App".to_owned(),
            "build".to_owned(),
        ])
        .expect("plan");
        assert_eq!(plan.project, Some(app));
        assert_eq!(plan.target.as_deref(), Some("App"));
        // Two roots name two builds.
        assert!(xcodebuild_plan(&[
            "-workspace".to_owned(),
            "App.xcworkspace".to_owned(),
            "-project".to_owned(),
            "App.xcodeproj".to_owned(),
        ])
        .is_err());
    }

    #[test]
    fn triples_name_the_platform_and_deployment_target() {
        assert_eq!(triple("arm64", "17.0"), "arm64-apple-ios17.0");
    }

    #[test]
    fn swift_imports_read_modules() {
        let text = "import AppIntents\n@_exported import PlayerIntents\n\
                    // import Nope\nimport struct Foundation.URL\n\
                    public import CoreGraphics\nimported = true\n";
        assert_eq!(
            swift_imports(text),
            ["AppIntents", "PlayerIntents", "Foundation", "CoreGraphics"]
        );
    }

    #[test]
    fn compiles_side_by_side_answer_in_their_order() {
        let mut commands: Vec<Command> = (0..20)
            .map(|n| {
                let mut cmd = Command::new("sh");
                cmd.arg("-c").arg(format!("echo {n}"));
                cmd
            })
            .collect();
        let outputs = run_side_by_side(commands.iter_mut().collect());
        let said: Vec<String> = outputs
            .into_iter()
            .map(|output| String::from_utf8(output.unwrap().unwrap().stdout).unwrap())
            .collect();
        let expected: Vec<String> = (0..20).map(|n| format!("{n}\n")).collect();
        assert_eq!(said, expected);
    }

    #[test]
    fn a_failed_compile_is_answered_and_stops_the_ones_not_started() {
        let mut commands: Vec<Command> = std::iter::once("exit 3")
            .chain(std::iter::repeat_n("sleep 0.2", 40))
            .map(|script| {
                let mut cmd = Command::new("sh");
                cmd.arg("-c").arg(script);
                cmd
            })
            .collect();
        let outputs = run_side_by_side(commands.iter_mut().collect());
        let first = outputs[0].as_ref().unwrap().as_ref().unwrap();
        assert_eq!(first.status.code(), Some(3));
        assert!(
            outputs.iter().any(Option::is_none),
            "the compiles left after the failure are not run"
        );
    }

    #[test]
    fn swift_modules_are_named_without_the_deployment_version() {
        assert_eq!(swift_target_stem("arm64-apple-ios17.0"), "arm64-apple-ios");
        assert_eq!(swift_target_stem("arm64-apple-ios"), "arm64-apple-ios");
        assert_eq!(
            swift_target_stem("x86_64-apple-ios17.5"),
            "x86_64-apple-ios"
        );
    }

    #[test]
    fn a_package_build_carries_its_package_and_runtime_on_the_command_line() {
        // swift-build's job builder drops a toolset's -Xfrontend -package-name
        // payload before the compile (measured on the swift-build backend),
        // so the name rides the swift build command line: without it, a
        // package's `package`-scoped sources - swift-protobuf's FieldTag,
        // swift-collections' internals - fail to compile.
        let args = swift_package_args();
        let args = args.iter().map(String::as_str).collect::<Vec<_>>();
        assert_eq!(
            &args[..4],
            ["-Xswiftc", "-package-name", "-Xswiftc", "xtool-package"],
            "the package name reaches every target's compiler as -Xswiftc
             flags, which the swift-build backend forwards to the frontend"
        );
        // The runtime reaches every link: a package's dynamic product links
        // through the driver, which names no Swift runtime of its own, and
        // the toolset's -Xlinker payload never arrives (measured: a package's
        // libStoreSwift.so links with no -lswiftCore and dies on the
        // compatibility archive's swift_once). -Xlinker names no compile.
        for lib in crate::sdk::swift_link_libraries() {
            assert!(
                args.windows(2)
                    .any(|pair| pair[0] == "-Xlinker" && pair[1] == format!("-l{lib}")),
                "-Xlinker -l{lib} is missing, and the link names no {lib}"
            );
        }
    }

    #[test]
    fn language_versions_drop_a_lone_minor() {
        assert_eq!(language_version("5.0"), "5");
        assert_eq!(language_version("6.0"), "6");
        assert_eq!(language_version("4.2"), "4.2");
        // Swift 4 mode is "4" to swiftc; pods still pin "4.0".
        assert_eq!(language_version("4.0"), "4");
        assert_eq!(language_version("4"), "4");
        assert_eq!(language_version("5"), "5");
        assert_eq!(language_version(""), "");
        // Xcode folds every Swift 5.x and 6.x language mode onto its major
        // version: a pod pinned to 5.2 compiles in
        // Swift 5 mode.
        assert_eq!(language_version("5.2"), "5");
        assert_eq!(language_version("5.5"), "5");
        assert_eq!(language_version("6.2"), "6");
    }

    #[test]
    fn swift_optimization_levels_name_the_flag_the_compiler_knows() {
        // Xcode's own spellings, as the projects carry them.
        assert_eq!(swift_optimization_flags("-Onone"), ["-Onone"]);
        assert_eq!(swift_optimization_flags("-Owholemodule"), ["-O"]);
        assert_eq!(swift_optimization_flags("-O"), ["-O"]);
        assert_eq!(swift_optimization_flags("-Osize"), ["-Osize"]);
        assert!(swift_optimization_flags("").is_empty());
    }

    #[test]
    fn module_names_are_identifiers() {
        assert_eq!(module_name("NetDisplay"), "NetDisplay");
        assert_eq!(module_name("My App"), "My_App");
        assert_eq!(module_name("2048"), "_2048");
        assert_eq!(module_name("@"), "_");
    }

    #[test]
    fn object_names_keep_same_stem_sources_apart() {
        let a = object_name(Path::new("/app/a/util.c"));
        let b = object_name(Path::new("/app/b/util.c"));
        assert!(a.starts_with("util-"));
        assert!(a.ends_with(".o"));
        assert_ne!(a, b);
        assert_eq!(a, object_name(Path::new("/app/a/util.c")));
    }

    /// The build-number phase: it runs `/usr/libexec/PlistBuddy`, a file no
    /// Linux carries, and the build's shim directory answers the name.
    #[test]
    fn a_scripts_macos_tool_paths_answer_this_builds() {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        for name in ["clang", "clang++", "PlistBuddy"] {
            std::fs::write(bin.join(name), "#!/bin/sh\n").unwrap();
        }
        let text = host_tool_paths(
            "v=$(/usr/libexec/PlistBuddy -c 'Print CFBundleVersion' Info.plist)\n\
             /usr/bin/clang++ -v\n\
             /usr/bin/clang -v\n\
             /usr/bin/python3 -c 'pass'\n",
            &bin,
        );
        let shim = |name: &str| format!("'{}'", bin.join(name).display());
        assert!(
            text.contains(&format!("$({} -c", shim("PlistBuddy"))),
            "{text}"
        );
        // The longer name is replaced first, so `clang++` keeps its `++`.
        assert!(text.contains(&shim("clang++")), "{text}");
        assert!(text.contains(&(shim("clang") + " -v")), "{text}");
        // A tool the build does not carry keeps its path: the script runs the
        // host's, and its absence is the script's own failure.
        assert!(text.contains("/usr/bin/python3"), "{text}");
    }

    /// VLC's strings phase names `Buildsystem/tools` for the folder its tree
    /// carries as `Buildsystem/Tools`; macOS answers either spelling.
    #[test]
    fn a_scripts_paths_take_the_filesystems_case() {
        let root = tempfile::tempdir().unwrap();
        let src = root.path();
        std::fs::create_dir_all(src.join("Buildsystem/Tools")).unwrap();
        std::fs::write(src.join("Buildsystem/Tools/update_strings.py"), "").unwrap();
        std::fs::create_dir_all(src.join("Resources/en.lproj")).unwrap();
        let env = BTreeMap::from([("SRCROOT".to_owned(), src.display().to_string())]);
        let text = case_paths(
            "python3 Buildsystem/tools/update_strings.py Resources/en.lproj/Localizable.strings\n\
             \"${SRCROOT}/buildsystem/tools/update_strings.py\" $SRCROOT/BuildSystem/Out/new.txt\n\
             curl https://example.com/buildsystem/tools ./resources/*.strings\n",
            src,
            &env,
        );
        assert_eq!(
            text,
            "python3 Buildsystem/Tools/update_strings.py Resources/en.lproj/Localizable.strings\n\
             \"${SRCROOT}/Buildsystem/Tools/update_strings.py\" $SRCROOT/Buildsystem/Out/new.txt\n\
             curl https://example.com/buildsystem/tools ./Resources/*.strings\n"
        );
    }

    #[test]
    fn a_target_that_imports_app_intents_is_found_by_its_imports() {
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str, text: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, text).unwrap();
            path
        };
        let plain = file("a.swift", "import SwiftUI\nlet x = \"import AppIntents\"\n");
        assert!(!imports_app_intents(std::slice::from_ref(&plain)));
        for text in [
            "import AppIntents\n",
            "  public import AppIntents // the system's\n",
            "@_exported import AppIntents\n",
        ] {
            let source = file("b.swift", text);
            assert!(imports_app_intents(&[plain.clone(), source]), "{text}");
        }
        assert!(!imports_app_intents(&[file(
            "c.swift",
            "import AppIntentsTesting\n"
        )]));
    }

    #[test]
    fn gcc_levels_become_clang_flags() {
        assert_eq!(c_optimization(Some("0")).as_deref(), Some("-O0"));
        assert_eq!(c_optimization(Some("s")).as_deref(), Some("-Os"));
        assert_eq!(c_optimization(Some("fast")).as_deref(), Some("-Ofast"));
        assert_eq!(c_optimization(Some("")), None);
        assert_eq!(c_optimization(None), None);
    }

    #[test]
    fn umbrellas_name_the_header_search_path() {
        let root = tempfile::tempdir().unwrap();
        let header = root.path().join("Public/KitCore/KitCore.h");
        std::fs::create_dir_all(header.parent().unwrap()).unwrap();
        std::fs::write(&header, "#import <KitCore/KITApp.h>\n").unwrap();
        let flat = root.path().join("include");
        std::fs::create_dir_all(&flat).unwrap();
        let map = root.path().join("KitCore.modulemap");
        std::fs::write(
            &map,
            format!(
                "module KitCore {{\numbrella header \"{}\"\numbrella \"{}\"\n}}\n",
                header.display(),
                flat.display()
            ),
        )
        .unwrap();
        // The umbrella header's grandparent answers `KitCore/KitCore.h`;
        // an umbrella directory is the search path its module name hangs in.
        assert_eq!(
            public_header_dirs(&map),
            vec![root.path().join("Public"), flat]
        );
    }

    #[test]
    fn a_bare_slice_archive_is_linked_under_the_name_it_carries() {
        let root = tempfile::tempdir().unwrap();
        // A slice named for its catalog is that archive, and only it.
        std::fs::write(root.path().join("MediaKit.a"), b"x").unwrap();
        assert_eq!(
            slice_archives(root.path(), "MediaKit"),
            [root.path().join("MediaKit.a")]
        );
        // libcore's slice carries the C library's archive, named for
        // nothing like the product, beside the slice's metadata: the link
        // reads the archive by the name on disk.
        std::fs::remove_file(root.path().join("MediaKit.a")).unwrap();
        std::fs::write(root.path().join("libcore_ffi.a"), b"x").unwrap();
        std::fs::write(root.path().join("info.plist"), b"x").unwrap();
        std::fs::create_dir(root.path().join("swift")).unwrap();
        assert_eq!(
            slice_archives(root.path(), "LibCoreFfi"),
            [root.path().join("libcore_ffi.a")]
        );
    }

    #[test]
    fn a_header_style_map_still_defines_its_module() {
        let root = tempfile::tempdir().unwrap();
        // DBSQLite's map: a header beside the map, no umbrella anywhere.
        // The checkout carries the module, and the app that imports that package
        // needs it: only a declared umbrella can be missing.
        let map = root.path().join("module.modulemap");
        std::fs::write(
            &map,
            "module DBSQLite [system] {\n    header \"shim.h\"\n    export *\n}\n",
        )
        .unwrap();
        assert!(!declares_missing_umbrella(&map));
        // A template naming an umbrella the tree does not carry - MediaKit's
        // beside a binary xcframework - names no module a compile can build.
        std::fs::write(
            &map,
            "module MediaKit {\n    umbrella header \"MediaKit.h\"\n}\n",
        )
        .unwrap();
        assert!(declares_missing_umbrella(&map));
        // The tree carrying the umbrella answers the module.
        std::fs::write(root.path().join("MediaKit.h"), "").unwrap();
        assert!(!declares_missing_umbrella(&map));
    }

    /// A native scratch gives a link the wanted products' targets and their
    /// dependencies: swift-protobuf's executables and tests stay out.
    #[test]
    fn a_native_scratch_links_its_products_closure() {
        let root = tempfile::tempdir().unwrap();
        let debug = root.path().join(toolchain::IOS_TRIPLE).join("debug");
        std::fs::create_dir_all(&debug).unwrap();
        std::fs::write(
            debug.join("description.json"),
            r#"{"targetDependencyMap": {
                "SwiftProtobuf": [],
                "SwiftProtobufPluginLibrary": ["SwiftProtobuf"],
                "protoc_gen_swift": ["SwiftProtobufPluginLibrary", "SwiftProtobuf"],
                "protoc": [],
                "SwiftProtobufTests": ["SwiftProtobuf"]
            }}"#,
        )
        .unwrap();
        let describe = serde_json::json!({
            "products": [
                {"name": "SwiftProtobuf", "targets": ["SwiftProtobuf"], "type": {"library": ["automatic"]}},
                {"name": "SwiftProtobufPluginLibrary", "targets": ["SwiftProtobufPluginLibrary"], "type": {"library": ["automatic"]}},
                {"name": "protoc-gen-swift", "targets": ["protoc-gen-swift"], "type": {"executable": null}},
            ],
            "targets": [
                {"name": "SwiftProtobuf", "c99name": "SwiftProtobuf"},
                {"name": "SwiftProtobufPluginLibrary", "c99name": "SwiftProtobufPluginLibrary"},
                {"name": "protoc-gen-swift", "c99name": "protoc_gen_swift"},
            ],
        });
        let wanted: BTreeSet<String> = ["SwiftProtobuf".to_owned()].into();
        let set = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<BTreeSet<_>>();
        assert_eq!(
            linked_targets(root.path(), &product_roots(&describe, Some(&wanted))),
            Some(set(&["SwiftProtobuf"]))
        );
        // Unnamed, the library products: the plugin library and its
        // dependency, and still no executable.
        assert_eq!(
            linked_targets(root.path(), &product_roots(&describe, None)),
            Some(set(&["SwiftProtobuf", "SwiftProtobufPluginLibrary"]))
        );
        // A root the map does not know leaves the scratch whole.
        let other: BTreeSet<String> = set(&["Lottie"]);
        assert_eq!(linked_targets(root.path(), &other), None);
    }

    /// One module's object enters a link once, however many scratches built
    /// it; two modules' objects of one name both do, in either layout.
    #[test]
    fn package_objects_are_one_per_module_and_file() {
        let objects =
            |paths: &[&str]| -> Vec<PathBuf> { paths.iter().map(PathBuf::from).collect() };
        let mut native = objects(&[
            "/b/ringrtc/arm64-apple-ios/debug/SignalRingRTC.build/Logging.swift.o",
            "/b/cocoalumberjack/arm64-apple-ios/debug/Logging.build/Logging.swift.o",
            "/b/libsignal/arm64-apple-ios/debug/LibSignalClient.build/Utils.swift.o",
            "/b/grdb/arm64-apple-ios/debug/GRDB.build/Utils.swift.o",
            "/b/other/arm64-apple-ios/debug/Logging.build/Logging.swift.o",
        ]);
        dedup_objects(&mut native);
        assert_eq!(
            native,
            objects(&[
                "/b/cocoalumberjack/arm64-apple-ios/debug/Logging.build/Logging.swift.o",
                "/b/grdb/arm64-apple-ios/debug/GRDB.build/Utils.swift.o",
                "/b/libsignal/arm64-apple-ios/debug/LibSignalClient.build/Utils.swift.o",
                "/b/ringrtc/arm64-apple-ios/debug/SignalRingRTC.build/Logging.swift.o",
            ])
        );
        let mut swiftbuild = objects(&[
            "/b/x/out/Intermediates.noindex/X.build/Debug-iphoneos/A-t.build/Objects-normal/arm64/U.o",
            "/b/y/out/Intermediates.noindex/Y.build/Debug-iphoneos/A-t.build/Objects-normal/arm64/U.o",
            "/b/y/out/Intermediates.noindex/Y.build/Debug-iphoneos/B-t.build/Objects-normal/arm64/U.o",
        ]);
        dedup_objects(&mut swiftbuild);
        assert_eq!(swiftbuild.len(), 2);
    }

    /// The native build's maps: a C target's beside its objects, a Swift
    /// target's Objective-C interface in its `include`.
    #[test]
    fn a_native_build_answers_its_c_and_swift_module_maps() {
        let root = tempfile::tempdir().unwrap();
        let debug = root.path().join(toolchain::IOS_TRIPLE).join("debug");
        let c = debug.join("GRKArrayDiff.build/module.modulemap");
        let swift = debug.join("MarqueeLabel.build/include/module.modulemap");
        for map in [&c, &swift] {
            std::fs::create_dir_all(map.parent().unwrap()).unwrap();
            std::fs::write(map, "module M {}\n").unwrap();
        }
        std::fs::create_dir_all(debug.join("Modules")).unwrap();
        assert_eq!(module_maps(root.path()), [c, swift]);
    }

    #[test]
    fn the_largest_icon_wins() {
        let root = tempfile::tempdir().unwrap();
        let catalog = root.path().join("Assets.xcassets");
        let set = catalog.join("AppIcon.appiconset");
        std::fs::create_dir_all(&set).unwrap();
        std::fs::write(
            set.join("Contents.json"),
            r#"{"images":[
                {"filename":"small.png","size":"29x29","scale":"3x"},
                {"filename":"big.png","size":"1024x1024","scale":"1x"}
            ]}"#,
        )
        .unwrap();
        assert_eq!(
            app_icon(&catalog, "AppIcon").unwrap(),
            Some(set.join("big.png"))
        );
        // A catalog without the named set ships no icon.
        assert_eq!(app_icon(&catalog, "Other").unwrap(), None);
    }

    #[test]
    fn image_areas_count_the_scale() {
        assert_eq!(image_area(Some("1024x1024"), Some("1x")), 1024 * 1024);
        assert_eq!(image_area(Some("512x512"), Some("2x")), 1024 * 1024);
        assert_eq!(image_area(Some("29x29"), Some("3x")), 29 * 29 * 9);
        assert_eq!(image_area(None, None), 0);
    }

    #[test]
    fn plist_expansion_reaches_every_string() {
        let mut d = dict_of(|d| {
            d.insert("CFBundleExecutable".to_owned(), Value::from("$(EXE)"));
            d.insert(
                "List".to_owned(),
                Value::from(vec![Value::from("$(EXE)"), Value::from("plain")]),
            );
            d.insert(
                "Nested".to_owned(),
                dict_with(|n| {
                    n.insert("Key".to_owned(), Value::from("$(EXE)!"));
                }),
            );
        });
        expand_values(&mut d, &|text| text.replace("$(EXE)", "NetDisplay"));
        assert_eq!(d.str("CFBundleExecutable"), Some("NetDisplay"));
        assert_eq!(d.array("List").unwrap()[1].as_string(), Some("plain"));
        assert_eq!(d.dict("Nested").unwrap().str("Key"), Some("NetDisplay!"));
    }

    #[test]
    fn app_defaults_fill_what_the_plist_left_out() {
        let mut d = Dictionary::new();
        d.insert("CFBundleExecutable".to_owned(), Value::from("TheApp"));
        let defaults = AppDefaults {
            bundle_id: "dev.xtool.app".to_owned(),
            executable: "App".to_owned(),
            name: "My App".to_owned(),
            version: "1.2".to_owned(),
            build: "7".to_owned(),
            min_os: "17.0".to_owned(),
            device_family: vec![1],
        };
        fill_app_defaults(&mut d, &defaults, Some("AppIcon"), Some("AppIcon.png"));
        // The plist's own value wins.
        assert_eq!(d.str("CFBundleExecutable"), Some("TheApp"));
        assert_eq!(d.str("CFBundleIdentifier"), Some("dev.xtool.app"));
        assert_eq!(d.str("CFBundleName"), Some("My App"));
        assert_eq!(d.str("CFBundleShortVersionString"), Some("1.2"));
        assert_eq!(d.int("CFBundleVersion"), None);
        assert_eq!(d.str("CFBundleVersion"), Some("7"));
        assert_eq!(d.str("MinimumOSVersion"), Some("17.0"));
        assert_eq!(d.array("UIDeviceFamily").unwrap().len(), 1);
        assert!(d.contains_key("UILaunchScreen"));
        assert_eq!(d.str("CFBundleIconName"), Some("AppIcon"));
        let icons = d.dict("CFBundleIcons").unwrap();
        let primary = icons.dict("CFBundlePrimaryIcon").unwrap();
        assert_eq!(primary.array("CFBundleIconFiles").unwrap().len(), 1);
    }

    #[test]
    fn an_empty_key_is_one_the_project_never_set() {
        // One app's plist carries `$(CURRENT_PROJECT_VERSION)`, which expands to
        // nothing; a bundle with an empty build version is refused at install.
        let mut d = dict_of(|d| {
            d.insert("CFBundleVersion".to_owned(), Value::from(""));
        });
        let defaults = AppDefaults {
            bundle_id: "dev.xtool.app".to_owned(),
            executable: "App".to_owned(),
            name: "App".to_owned(),
            version: "1.0".to_owned(),
            build: "42".to_owned(),
            min_os: "17.0".to_owned(),
            device_family: Vec::new(),
        };
        fill_app_defaults(&mut d, &defaults, None, None);
        assert_eq!(d.str("CFBundleVersion"), Some("42"));
    }

    /// One slice's entry, as a catalog's Info.plist spells it.
    fn slice(
        identifier: &str,
        library: &str,
        platform: &str,
        variant: bool,
        archs: &[&str],
    ) -> Value {
        dict_with(|d| {
            d.insert("LibraryIdentifier".to_owned(), Value::from(identifier));
            d.insert("LibraryPath".to_owned(), Value::from(library));
            d.insert("SupportedPlatform".to_owned(), Value::from(platform));
            if variant {
                d.insert(
                    "SupportedPlatformVariant".to_owned(),
                    Value::from("simulator"),
                );
            }
            d.insert(
                "SupportedArchitectures".to_owned(),
                Value::from(archs.iter().map(|a| Value::from(*a)).collect::<Vec<_>>()),
            );
        })
    }

    fn catalog(path: &Path, entries: Vec<Value>) {
        std::fs::create_dir_all(path).unwrap();
        plist::Value::from(Dictionary::from_iter([(
            "AvailableLibraries".to_owned(),
            Value::from(entries),
        )]))
        .to_file_xml(path.join("Info.plist"))
        .unwrap();
    }

    #[test]
    fn xcframework_slices_pick_the_device_architecture() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("Foo.xcframework");
        // A slice is the directory its identifier names, and the reader
        // checks the promise: both slices the catalog lists are on disk.
        std::fs::create_dir_all(path.join("ios-arm64/Foo.framework")).unwrap();
        std::fs::create_dir_all(path.join("ios-arm64_x86_64-simulator/Foo.framework")).unwrap();
        catalog(
            &path,
            vec![
                slice(
                    "ios-arm64_x86_64-simulator",
                    "Foo.framework",
                    "iOS",
                    true,
                    &["arm64", "x86_64"],
                ),
                slice("ios-arm64", "Foo.framework", "iOS", false, &["arm64"]),
            ],
        );

        let (dir, name) = xcframework_slice(&path, "arm64").unwrap();
        assert_eq!(dir, path.join("ios-arm64"));
        assert_eq!(name, "Foo");
        // The x86_64 of the simulator slice answers no device link: the
        // device slice carries arm64 alone, and the error says so.
        let error = xcframework_slice(&path, "x86_64").unwrap_err().to_string();
        assert!(error.contains("carries no iOS slice for x86_64"), "{error}");
    }

    #[test]
    fn a_packages_module_maps_are_its_targets() {
        // mobilecoin-swift's shape: a map in no target, beside the binary
        // target whose slice carries the module.
        let dir = tempfile::tempdir().unwrap();
        for map in [
            "Sources/Kit/include/module.modulemap",
            "Vendor/libmobilecoin/include/module.modulemap",
        ] {
            let path = dir.path().join(map);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "module X {}\n").unwrap();
        }
        let describe = serde_json::json!({"targets": [
            {"name": "Kit", "type": "library", "path": "Sources/Kit"},
            {"name": "LibMobileCoin", "type": "binary", "path": "remote/archive/lib.zip"},
        ]});
        assert_eq!(
            source_module_maps(dir.path(), &describe),
            [dir.path().join("Sources/Kit/include/module.modulemap")]
        );
        // A package that does not describe itself has its checkout read.
        assert_eq!(
            source_module_maps(dir.path(), &serde_json::Value::Null).len(),
            2
        );
    }

    #[test]
    fn a_library_slice_answers_its_archive() {
        // MeloNX's libSPIRV.xcframework: a static archive and its headers,
        // no framework, linked by the archive's path.
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("libSPIRV.xcframework");
        std::fs::create_dir_all(path.join("ios-arm64/Headers")).unwrap();
        std::fs::write(path.join("ios-arm64/libSPIRV.a"), "!<arch>\n").unwrap();
        catalog(
            &path,
            vec![slice("ios-arm64", "libSPIRV.a", "iOS", false, &["arm64"])],
        );
        let (dir, library) = xcframework_library(&path, "arm64").unwrap();
        assert_eq!(dir, path.join("ios-arm64"));
        assert_eq!(library, path.join("ios-arm64/libSPIRV.a"));
        assert_eq!(xcframework_slice(&path, "arm64").unwrap().1, "libSPIRV");
    }

    #[test]
    fn a_catalog_of_simulator_slices_answers_no_device() {
        // The old reader answered an empty `SupportedPlatform` with any
        // slice, and read no `SupportedPlatformVariant` at all: a catalog
        // that carries only the simulator has no answer for a device
        // build, and the build must hear that, not link a simulator
        // binary into a device app.
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("Foo.xcframework");
        std::fs::create_dir_all(path.join("ios-arm64_x86_64-simulator/Foo.framework")).unwrap();
        catalog(
            &path,
            vec![slice(
                "ios-arm64_x86_64-simulator",
                "Foo.framework",
                "iOS",
                true,
                &["arm64"],
            )],
        );
        let error = xcframework_slice(&path, "arm64").unwrap_err().to_string();
        assert!(error.contains("carries no iOS device slice"), "{error}");
    }

    #[test]
    fn a_catalog_must_carry_the_slice_it_promises() {
        // A catalog trimmed by hand, or a copy that lost its directory:
        // the Info.plist promises a slice the bundle does not contain, and
        // the build stops naming it - not the link that dies later on the
        // framework that is not there.
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("Foo.xcframework");
        catalog(
            &path,
            vec![slice(
                "ios-arm64",
                "Foo.framework",
                "iOS",
                false,
                &["arm64"],
            )],
        );
        let error = xcframework_slice(&path, "arm64").unwrap_err().to_string();
        assert!(
            error.contains("promises a slice named ios-arm64"),
            "{error}"
        );
    }

    #[test]
    fn a_slice_missing_a_key_fails_the_read() {
        // The keys are not optional: a slice that names no platform, no
        // library or no architecture is a catalog the build cannot read,
        // and the error names the key.
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("Foo.xcframework");
        std::fs::create_dir_all(path.join("ios-arm64/Foo.framework")).unwrap();
        catalog(
            &path,
            vec![dict_with(|d| {
                d.insert("LibraryIdentifier".to_owned(), Value::from("ios-arm64"));
                d.insert("LibraryPath".to_owned(), Value::from("Foo.framework"));
                d.insert(
                    "SupportedArchitectures".to_owned(),
                    Value::from(vec![Value::from("arm64")]),
                );
            })],
        );
        let error = xcframework_slice(&path, "arm64").unwrap_err().to_string();
        assert!(
            error.contains("a slice carries no SupportedPlatform"),
            "{error}"
        );
    }

    #[test]
    fn a_bundle_layout_names_the_paths_a_script_reads() {
        let layout = Layout::bundle(
            Path::new("/out/Release-iphoneos/Shell.app"),
            "Shell",
            Some(Path::new("/src/app/Info.plist")),
        );
        assert_eq!(layout.contents_folder, "Shell.app");
        assert_eq!(layout.full_product_name, "Shell.app");
        assert_eq!(layout.executable_path, "Shell.app/Shell");
        assert_eq!(layout.product_settings_path, "/src/app/Info.plist");

        let plain = Layout::outside_bundle();
        assert_eq!(plain.contents_folder, "");
        assert_eq!(plain.executable_path, "");
    }

    /// The folders CocoaPods' scripts copy into: an iOS bundle is shallow,
    /// so its resources are at its top. A resources script exits without
    /// copying anything when the variable is not set at all.
    #[test]
    fn a_bundle_names_its_folders_to_a_script() {
        let folders: BTreeMap<String, String> = Layout::bundle(
            Path::new("/out/Debug-iphoneos/VLC for iOS.app"),
            "VLC for iOS",
            None,
        )
        .folders()
        .into_iter()
        .collect();
        assert_eq!(
            folders["UNLOCALIZED_RESOURCES_FOLDER_PATH"],
            "VLC for iOS.app"
        );
        assert_eq!(folders["EXECUTABLE_FOLDER_PATH"], "VLC for iOS.app");
        assert_eq!(
            folders["FRAMEWORKS_FOLDER_PATH"],
            "VLC for iOS.app/Frameworks"
        );
        assert_eq!(folders["PLUGINS_FOLDER_PATH"], "VLC for iOS.app/PlugIns");
        assert_eq!(folders["INFOPLIST_PATH"], "VLC for iOS.app/Info.plist");
        assert_eq!(folders["WRAPPER_EXTENSION"], "app");

        let plain: BTreeMap<String, String> =
            Layout::outside_bundle().folders().into_iter().collect();
        assert_eq!(plain["EXECUTABLE_FOLDER_PATH"], ".");
        assert!(!plain.contains_key("UNLOCALIZED_RESOURCES_FOLDER_PATH"));
    }

    /// A script phase's files are spelled as its script reads them: a
    /// folder of the bundle is no build setting, and CocoaPods names its
    /// outputs inside one.
    #[test]
    fn a_script_phases_files_are_spelled_with_its_environment() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("App.xcodeproj");
        std::fs::create_dir(&project).unwrap();
        std::fs::write(
            project.join("project.pbxproj"),
            r#"// !$*UTF8*$!
{ archiveVersion = 1; objectVersion = 56; rootObject = ROOT;
  objects = {
    ROOT = { isa = PBXProject; buildConfigurationList = PL; targets = (T); mainGroup = G; };
    G = { isa = PBXGroup; children = (); sourceTree = "<group>"; };
    PL = { isa = XCConfigurationList; buildConfigurations = (PD); };
    PD = { isa = XCBuildConfiguration; name = Debug; buildSettings = { SDKROOT = iphoneos; }; };
    T = { isa = PBXNativeTarget; name = App; buildConfigurationList = TL; buildPhases = (); productType = "com.apple.product-type.application"; };
    TL = { isa = XCConfigurationList; buildConfigurations = (TD); };
    TD = { isa = XCBuildConfiguration; name = Debug; buildSettings = { PRODUCT_NAME = App; }; };
  };
}"#,
        )
        .unwrap();
        let project = Project::open(&project).unwrap();
        let settings = project
            .target("App")
            .unwrap()
            .settings(Some("Debug"), None)
            .unwrap();
        let known = BTreeMap::from([
            (
                "TARGET_BUILD_DIR".to_owned(),
                "/out/Debug-iphoneos".to_owned(),
            ),
            (
                "UNLOCALIZED_RESOURCES_FOLDER_PATH".to_owned(),
                "App.app".to_owned(),
            ),
        ]);
        let env = script_phase_env(
            &settings,
            Path::new("/w/Generated"),
            &["$(DERIVED_FILE_DIR)/in.txt".to_owned()],
            &[
                "${TARGET_BUILD_DIR}/${UNLOCALIZED_RESOURCES_FOLDER_PATH}/Login.storyboardc"
                    .to_owned(),
            ],
            &known,
        );
        let get = |key: &str| env.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
        assert_eq!(get("SCRIPT_INPUT_FILE_0"), Some("/w/Generated/in.txt"));
        assert_eq!(
            get("SCRIPT_OUTPUT_FILE_0"),
            Some("/out/Debug-iphoneos/App.app/Login.storyboardc")
        );
        let deps = ScriptDeps::from_env(&env, Path::new("/src"));
        assert_eq!(deps.inputs, [PathBuf::from("/w/Generated/in.txt")]);
        assert_eq!(
            deps.outputs,
            [PathBuf::from(
                "/out/Debug-iphoneos/App.app/Login.storyboardc"
            )]
        );
    }

    #[test]
    fn a_headerless_copy_leaves_a_frameworks_build_interface_behind() {
        let dir = tempfile::tempdir().unwrap();
        let framework = dir.path().join("Kit.framework");
        for file in [
            "Kit",
            "Info.plist",
            "Headers/Kit.h",
            "PrivateHeaders/Kit_Private.h",
            "Modules/Kit.swiftmodule/arm64-apple-ios.swiftmodule",
            "Fonts.bundle/A.ttf",
        ] {
            let path = framework.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, file).unwrap();
        }
        let to = dir.path().join("App.app/Frameworks/Kit.framework");
        // An earlier copy kept the headers; this one removes them.
        std::fs::create_dir_all(to.join("Headers")).unwrap();
        std::fs::write(to.join("Headers/Kit.h"), "old").unwrap();
        copy_tree_except(&framework, &to, &["Headers", "PrivateHeaders", "Modules"]).unwrap();
        let mut left: Vec<String> = Vec::new();
        let mut stack = vec![to.clone()];
        while let Some(at) = stack.pop() {
            for entry in std::fs::read_dir(at).unwrap().flatten() {
                if entry.path().is_dir() {
                    stack.push(entry.path());
                } else {
                    let path = entry.path();
                    left.push(path.strip_prefix(&to).unwrap().display().to_string());
                }
            }
        }
        left.sort();
        assert_eq!(left, ["Fonts.bundle/A.ttf", "Info.plist", "Kit"]);
    }

    #[test]
    fn a_binary_targets_framework_answers_its_own_and_lowercase_name() {
        let dir = tempfile::tempdir().unwrap();
        let catalog = dir.path().join("Deps/OpenSSL.xcframework");
        std::fs::create_dir_all(catalog.join("ios-arm64/OpenSSL.framework/Headers")).unwrap();
        std::fs::write(
            catalog.join("Info.plist"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict><key>AvailableLibraries</key><array><dict>
<key>LibraryIdentifier</key><string>ios-arm64</string>
<key>LibraryPath</key><string>OpenSSL.framework</string>
<key>SupportedArchitectures</key><array><string>arm64</string></array>
<key>SupportedPlatform</key><string>ios</string>
</dict></array></dict></plist>"#,
        )
        .unwrap();
        let scratch = dir.path().join("scratch");
        let frameworks = package_frameworks(&[dir.path()], &scratch, "arm64").unwrap();
        // The umbrella header's `<OpenSSL/ssl.h>` reads the one name, a
        // source's `<openssl/pem.h>` the other.
        assert!(frameworks.join("OpenSSL.framework/Headers").is_dir());
        assert!(frameworks.join("openssl.framework/Headers").is_dir());
        // A package with no binary framework needs no directory.
        assert!(package_frameworks(&[&scratch.join("none")], &scratch, "arm64").is_none());
    }

    #[test]
    fn a_finder_zips_resource_forks_are_no_frameworks() {
        let dir = tempfile::tempdir().unwrap();
        for path in [
            "Kit/Kit.xcframework/Info.plist",
            "Kit/__MACOSX/Kit.xcframework/._Info.plist",
        ] {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "").unwrap();
        }
        let mut found = Vec::new();
        find_xcframeworks_all(dir.path(), &mut found);
        assert_eq!(found, [dir.path().join("Kit/Kit.xcframework")]);
    }

    #[test]
    fn a_framework_is_dynamic_when_its_binary_is_a_dylib() {
        let dir = tempfile::tempdir().unwrap();
        let framework = |name: &str, binary: &[u8]| {
            let path = dir.path().join(format!("{name}.framework"));
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(path.join(name), binary).unwrap();
            path
        };
        let mut dylib = vec![0xcf, 0xfa, 0xed, 0xfe, 12, 0, 0, 1, 0, 0, 0, 0];
        dylib.extend(6u32.to_le_bytes());
        let mut object = dylib.clone();
        object[12] = 1;
        assert!(is_dynamic_framework(&framework("Kit", &dylib)));
        assert!(!is_dynamic_framework(&framework(
            "Archive",
            b"!<arch>\nmember"
        )));
        assert!(!is_dynamic_framework(&framework("Object", &object)));
        let mut fat = vec![0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 1, 0, 0, 0, 12, 0, 0, 0, 0];
        fat.extend(32u32.to_be_bytes());
        fat.resize(32, 0);
        fat.extend(&dylib);
        assert!(is_dynamic_framework(&framework("Universal", &fat)));
    }

    #[test]
    fn a_copy_destination_is_a_folder_in_the_bundle() {
        assert_eq!(copy_destination("", 13), "PlugIns");
        assert_eq!(copy_destination("", 16), "", "products dir is the bundle");
    }

    #[test]
    fn a_rule_script_is_told_its_file_and_its_outputs() {
        let outputs = [
            "/w/Generated/mach_excServer.h".to_owned(),
            "/w/Generated/mach_excServer.c".to_owned(),
        ];
        let env = rule_env(
            Path::new("/dev/usr/include/mach/mach_exc.defs"),
            Path::new("/w/Generated"),
            &outputs,
        );
        let got = |key: &str| {
            env.iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.clone())
                .unwrap_or_default()
        };
        assert_eq!(got("DERIVED_FILE_DIR"), "/w/Generated");
        assert_eq!(
            got("SCRIPT_INPUT_FILE"),
            "/dev/usr/include/mach/mach_exc.defs"
        );
        assert_eq!(got("SCRIPT_INPUT_FILE_COUNT"), "1");
        assert_eq!(got("SCRIPT_OUTPUT_FILE_1"), "/w/Generated/mach_excServer.c");
        assert_eq!(got("SCRIPT_OUTPUT_FILE_COUNT"), "2");
        assert_eq!(
            got("SCRIPT_OUTPUT_FILES"),
            "/w/Generated/mach_excServer.h /w/Generated/mach_excServer.c"
        );
    }

    #[test]
    fn a_compile_step_never_sees_the_linker_flag() {
        let shim = clang_shim(
            Path::new("/tc/bin/clang"),
            "arm64-apple-ios11.0",
            Path::new("/sdk"),
            Some(Path::new("/toolset/bin/ld64.lld")),
            None,
        );
        let base = "exec '/tc/bin/clang' -target arm64-apple-ios11.0 -isysroot '/sdk'";
        // Linking names the linker, compiling does not.
        assert!(
            shim.contains(&format!("{base} -fuse-ld='/toolset/bin/ld64.lld' \"$@\"")),
            "{shim}"
        );
        assert!(shim.contains(&format!("{base} \"$@\"")), "{shim}");

        let plain = clang_shim(
            Path::new("/tc/bin/clang"),
            "t",
            Path::new("/sdk"),
            None,
            None,
        );
        assert!(!plain.contains("-fuse-ld"), "{plain}");
    }

    #[test]
    fn the_shim_builds_for_the_machine_when_the_script_asks_for_the_macos_sdk() {
        let root = tempfile::tempdir().unwrap();
        // The toolchain's clang, answering with the arguments it was given.
        let host = root.path().join("clang");
        write_script(&host, "#!/bin/sh\nprintf '%s\\n' \"$@\"\n").unwrap();
        let file = root.path().join("clang-shim");
        let script = clang_shim(
            &host,
            "arm64-apple-ios17.0",
            Path::new("/iPhone.sdk"),
            None,
            Some(Path::new("/bundle/MacOSX.sdk")),
        );
        write_script(&file, &script).unwrap();
        let run = |env: [(&str, &str); 2]| {
            let mut cmd = Command::new(&file);
            cmd.arg("-c").arg("x.c");
            for (key, value) in env {
                cmd.env(key, value);
            }
            String::from_utf8_lossy(&cmd.output().unwrap().stdout).into_owned()
        };
        // A macOS SDKROOT with no toolchain file is the script's own host
        // build: the toolchain's clang sees the arguments unchanged.
        let native = run([
            ("SDKROOT", "/bundle/MacOSX.sdk"),
            ("CMAKE_TOOLCHAIN_FILE", ""),
        ]);
        assert_eq!(native, "-c\nx.c\n", "script:\n{script}\nout: {native}");
        // The build's own SDKROOT, and the macOS name under the build's
        // toolchain file, keep the target and sysroot baked in.
        let target = run([("SDKROOT", "iphoneos"), ("CMAKE_TOOLCHAIN_FILE", "")]);
        assert!(target.contains("-isysroot\n/iPhone.sdk\n"), "{target}");
        let cross = run([
            ("SDKROOT", "/bundle/MacOSX.sdk"),
            ("CMAKE_TOOLCHAIN_FILE", "/bin/ios.toolchain.cmake"),
        ]);
        assert!(cross.contains("-target\narm64-apple-ios17.0\n"), "{cross}");
    }

    #[test]
    fn the_cmake_toolchain_names_the_device_for_a_script_s_cross_build() {
        let file = cmake_toolchain(
            "arm64",
            Path::new("/iPhone.sdk"),
            Path::new("/bin/clang"),
            Path::new("/bin/clang++"),
        );
        for line in [
            "set(CMAKE_SYSTEM_NAME iOS)",
            "set(CMAKE_SYSTEM_PROCESSOR arm64)",
            "set(CMAKE_OSX_SYSROOT '/iPhone.sdk')",
            "set(CMAKE_OSX_ARCHITECTURES arm64)",
            "set(CMAKE_C_COMPILER '/bin/clang')",
            "set(CMAKE_CXX_COMPILER '/bin/clang++')",
            "set(CMAKE_TRY_COMPILE_TARGET_TYPE STATIC_LIBRARY)",
        ] {
            assert!(file.contains(line), "{file}");
        }
    }

    #[test]
    fn xcrun_find_and_execution_use_target_wrappers_including_archivers() {
        let root = tempfile::tempdir().unwrap();
        let shims = root.path().join("build tools");
        let host = root.path().join("host tools");
        std::fs::create_dir_all(&shims).unwrap();
        std::fs::create_dir_all(&host).unwrap();
        write_script(&host.join("clang"), "#!/bin/sh\nprintf '%s\\n' \"$@\"\n").unwrap();
        write_script(&host.join("ar"), "#!/bin/sh\necho wrong-host-archiver\n").unwrap();
        write_script(
            &shims.join("clang"),
            &clang_shim(
                &host.join("clang"),
                "arm64-apple-ios17.0",
                Path::new("/iPhone SDK"),
                Some(Path::new("/ios/ld")),
                None,
            ),
        )
        .unwrap();
        write_script(&shims.join("ar"), "#!/bin/sh\necho target-archiver\n").unwrap();
        write_script(
            &shims.join("xcrun"),
            &xcrun_shim(Path::new("/iPhone SDK"), "27.1", &host, &shims),
        )
        .unwrap();
        let find = Command::new(shims.join("xcrun"))
            .args(["--sdk", "iphoneos", "--find", "clang"])
            .output()
            .unwrap();
        assert!(find.status.success());
        let compiler = String::from_utf8(find.stdout).unwrap();
        assert_eq!(compiler.trim(), shims.join("clang").to_str().unwrap());
        let direct = Command::new(shims.join("xcrun"))
            .args(["--sdk", "iphoneos", "clang", "-c", "dep.c"])
            .output()
            .unwrap();
        let found = Command::new(compiler.trim())
            .args(["-c", "dep.c"])
            .output()
            .unwrap();
        assert!(direct.status.success() && found.status.success());
        assert_eq!(direct.stdout, found.stdout);
        assert_eq!(
            String::from_utf8(direct.stdout).unwrap(),
            "-target\narm64-apple-ios17.0\n-isysroot\n/iPhone SDK\n-c\ndep.c\n"
        );
        let archive = Command::new(shims.join("xcrun"))
            .args(["--sdk", "iphoneos", "ar"])
            .output()
            .unwrap();
        assert!(archive.status.success());
        assert_eq!(archive.stdout, b"target-archiver\n");
        assert!(!Command::new(shims.join("xcrun"))
            .args(["--find", "missing"])
            .status()
            .unwrap()
            .success());
    }

    #[test]
    fn storyboards_are_the_interfaces_ibtool_compiles() {
        assert!(is_storyboard(Path::new("/app/Terminal.storyboard")));
        assert!(is_storyboard(Path::new("/app/About.xib")));
        assert!(!is_storyboard(Path::new("/app/icon.png")));
    }

    #[test]
    fn the_targeted_families_become_ibtools_device_flags() {
        assert_eq!(target_devices("1,2"), ["iphone", "ipad"]);
        assert_eq!(target_devices("2"), ["ipad"]);
        assert_eq!(
            target_devices("1,2,3,4,7"),
            ["iphone", "ipad", "appleTV", "carPlay", "vision"]
        );
        // A family ibtool does not know names no device.
        assert!(target_devices("5").is_empty());
    }

    #[test]
    fn pins_come_from_the_workspace_resolved_file() {
        let root = tempfile::tempdir().unwrap();
        let project_dir = root.path().join("App.xcodeproj");
        let shared = project_dir.join("project.xcworkspace/xcshareddata/swiftpm");
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::write(
            project_dir.join("project.pbxproj"),
            "// !$*UTF8*$!\n{\n\tarchiveVersion = 1;\n\tclasses = {};\n\tobjectVersion = 56;\n\tobjects = {\n\t\tAA01 = {isa = PBXProject; attributes = {}; mainGroup = AA03; productRefGroup = AA04; projectDirPath = \"\"; projectRoot = \"\"; targets = (); };\n\t\tAA03 = {isa = PBXGroup; children = (); sourceTree = \"<group>\"; };\n\t};\n\trootObject = AA01;\n}\n",
        )
        .unwrap();
        std::fs::write(
            shared.join("Package.resolved"),
            r#"{"pins":[{"identity":"swift-collections","location":"https://github.com/apple/swift-collections","state":{"revision":"af2dbc5","version":"1.1.4"}}],"version":3}"#,
        )
        .unwrap();
        let project = Project::open(&project_dir).unwrap();
        let pins = load_pins(&project);
        assert_eq!(
            pins.get("swift-collections").map(String::as_str),
            Some("af2dbc5")
        );
    }

    #[test]
    fn a_packages_resolution_takes_the_workspaces_pins() {
        // paykit's checkout pins swift-log 1.5.2, the version its own
        // resolution answered; the workspace pins 1.4.0, and Xcode's one
        // graph resolves every package to one version. The identities the
        // two files share take the workspace's state - the `version` that
        // answers the manifest's range and the `revision` the checkout
        // moves to - and a pin the workspace has no answer for is dropped:
        // it is a dependency no product of the app reaches, and the
        // package's own pin of it (lottie-ios's airbnb/swift 1.0.6, whose
        // manifest refuses Linux) is not Xcode's to honor.
        let mut file: serde_json::Value = serde_json::from_str(
            r#"{"pins":[
                 {"identity":"swift-log","state":{"revision":"r152","version":"1.5.2"}},
                 {"identity":"swift-collections","state":{"revision":"rc","version":"1.1.0"}}
               ],"version":2}"#,
        )
        .unwrap();
        let states: BTreeMap<String, serde_json::Value> = serde_json::from_str(
            r#"{"swift-log":{"revision":"r140","version":"1.4.0","branch":null}}"#,
        )
        .unwrap();
        assert!(merge_pin_states(&mut file, &states));
        let pins = file["pins"].as_array().unwrap();
        assert_eq!(pins[0]["state"]["version"], "1.4.0");
        assert_eq!(pins[0]["state"]["revision"], "r140");
        assert_eq!(
            pins.len(),
            1,
            "the workspace does not resolve swift-collections"
        );
        // The file answers the workspace already: a second merge moves
        // nothing.
        assert!(!merge_pin_states(&mut file, &states));
    }

    #[test]
    fn package_objects_answer_by_the_target_that_built_them() {
        // Each target's objects live under a directory naming it, a test
        // bundle's objects answer no link, and a dependency's build sits
        // inside the package's scratch beside the package's own: swift-log's
        // Logging.build answers the Logging product's scratch and
        // paykit's alike, and the merge hands one module's code to a
        // link. The module target wears the same `-t` suffix and joins the
        // link; the test target's directory, named with the Tests suffix
        // the manifest spells, does not.
        let root = tempfile::tempdir().unwrap();
        let intermediates = root.path().join("out/Intermediates.noindex");
        for dir in [
            "swift-log.build/Release-iphoneos-arm64/Logging.build/Objects-normal/arm64",
            "swift-log.build/Release-iphoneos-arm64/Logging-t.build/Objects-normal/arm64",
            "swift-log.build/Release-iphoneos-arm64/LoggingTests-t.build/Objects-normal/arm64",
        ] {
            let dir = intermediates.join(dir);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("Logging.o"), "o").unwrap();
        }
        let mut targets: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
        collect_objects(&intermediates, None, &mut targets);
        assert_eq!(
            targets.keys().cloned().collect::<Vec<_>>(),
            vec!["Logging-t.build".to_owned(), "Logging.build".to_owned()]
        );
        assert_eq!(targets["Logging.build"].len(), 1);
    }

    #[test]
    fn a_tag_version_is_its_last_number_run() {
        assert_eq!(tag_version("v1.2.0"), Some(vec![1, 2, 0]));
        assert_eq!(tag_version("prefix-1.3.0"), Some(vec![1, 3, 0]));
        assert_eq!(tag_version("release/2"), Some(vec![2]));
        assert_eq!(tag_version("no-digits"), None);
    }

    #[test]
    fn a_requirement_picks_the_highest_tag_it_allows() {
        let tags: Vec<String> = ["1.0.0", "1.1.4", "2.0.0", "v1.2.0", "prefix-1.3.0"]
            .map(String::from)
            .to_vec();
        assert_eq!(
            pick_tag(&tags, &Requirement::Exact("1.2.0".into())).as_deref(),
            Some("v1.2.0")
        );
        assert_eq!(
            pick_tag(&tags, &Requirement::UpToNextMajor("1.0.0".into())).as_deref(),
            Some("prefix-1.3.0")
        );
        assert_eq!(
            pick_tag(&tags, &Requirement::UpToNextMinor("1.1.0".into())).as_deref(),
            Some("1.1.4")
        );
        assert_eq!(pick_tag(&tags, &Requirement::Branch("main".into())), None);
    }

    #[test]
    fn a_test_target_leaves_its_objects_out_of_the_link() {
        let root = tempfile::tempdir().unwrap();
        let build = root.path().join("out/Intermediates.noindex");
        let module = build
            .join("Store.build/Release-iphoneos-arm64/StoreSwift-t.build/Objects-normal/arm64");
        let tests = build
            .join("Store.build/Release-iphoneos-arm64/StoreTests-t.build/Objects-normal/arm64");
        let support = build
            .join("Store.build/Release-iphoneos-arm64/TestUtilities-t.build/Objects-normal/arm64");
        for dir in [&module, &tests, &support] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(module.join("StoreSwift.o"), b"store code, no test runtime").unwrap();
        std::fs::write(tests.join("StoreTests.o"), b"import XCTest").unwrap();
        std::fs::write(
            support.join("TestUtilities.o"),
            b"links XCTest for its helpers",
        )
        .unwrap();
        let mut targets: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
        collect_objects(&build, None, &mut targets);
        let keys: Vec<&str> = targets.keys().map(String::as_str).collect();
        assert_eq!(keys, ["StoreSwift-t.build"]);
    }
}
