//! Building the Darwin Swift SDK that makes iOS builds work on Linux.
//!
//! A Darwin SDK is a SwiftPM *artifact bundle*: `info.json` describes it,
//! `swift-sdk.json` maps target triples to SDK roots inside a copy of Xcode's
//! `Contents/Developer`, and `toolset.json` names the LLVM linker and librarian
//! that stand in for Apple's. [`Builder`] assembles one from an `Xcode.app`
//! and the machine's own tools - the Swift toolchain's binaries, a Mach-O
//! linker found by probe - and [`DarwinSDK`] locates and installs the bundle
//! in the directory SwiftPM scans. The builder downloads nothing.
//!
//! The installer can be an `Xcode.app` or a `.xip`, which [`crate::xip`]
//! unpacks as it streams.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

use crate::pack::copy_item;
use crate::paths;
use crate::plistx;
use crate::{Error, Result};

/// Bumped whenever the builder's layout changes, so an installed SDK knows it
/// has to be rebuilt.
pub const SDK_EPOCH: u32 = 20;

/// The version string written to `darwin-sdk-version.txt`, and the version an
/// installed SDK is compared against.
pub fn current_sdk_version() -> String {
    format!("epoch={SDK_EPOCH}")
}

/// What the SDK is built from.
#[derive(Debug)]
pub enum Input {
    /// An Xcode installer archive, unpacked by [`crate::xip`].
    Xip(PathBuf),
    /// An older Xcode's disk image, read by [`crate::dmg`]. Its SDKs can be
    /// imported; a base bundle needs a Swift toolchain no such Xcode carries.
    Dmg(PathBuf),
    /// An unpacked `Xcode.app`.
    App(PathBuf),
}

impl Input {
    /// Classify `path`, checking that it is what it claims to be.
    pub fn detect(path: &Path) -> Result<Input> {
        if !path.exists() {
            return Err(Error::msg(format!(
                "Could not read file or directory at path '{}'.\n  See 'xtool help sdk' for usage.",
                path.display()
            )));
        }
        if path.is_dir() {
            let dev_dir = path.join("Contents/Developer");
            if !dev_dir.is_dir() {
                return Err(Error::msg(format!(
                    "The provided directory at '{}' does not appear to be a version of Xcode: could not read '{}'.",
                    path.display(),
                    dev_dir.display()
                )));
            }
            return Ok(Self::App(path.to_path_buf()));
        }

        let magic = {
            use std::io::Read;
            let mut head = [0u8; 4];
            let mut file = std::fs::File::open(path)?;
            let read = file.read(&mut head)?;
            head[..read].to_vec()
        };
        if crate::dmg::is_image(path) {
            return Ok(Self::Dmg(path.to_path_buf()));
        }
        if !magic.starts_with(b"xar!") {
            return Err(Error::msg(format!(
                "The file at '{}' does not appear to be a valid XIP or DMG file.",
                path.display()
            )));
        }
        Ok(Self::Xip(path.to_path_buf()))
    }
}

/// How much of Xcode the SDK keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Only the files xtool uses. Smallest, and cannot be updated in place.
    BuildSlim,
    /// Keeps a copy of `Xcode.app/Contents/Developer` inside the bundle.
    BuildNormal,
    /// Refreshes a normal SDK in place, hard-linking to the Xcode copy it owns.
    Update,
}

impl Mode {
    /// Normal and update SDKs retain Xcode's developer directory, so their
    /// developer files are linked instead of stored twice.
    fn uses_hard_links(self) -> bool {
        matches!(self, Self::BuildNormal | Self::Update)
    }
}

/// The children of `Xcode.app/Contents` an SDK's own Xcode copy needs.
const EXPECTED_XCODE_CHILDREN: [&str; 3] = ["Info.plist", "version.plist", "Developer"];

/// A node of the path filter that decides which files of Xcode the SDK keeps.
///
/// An empty `names` is a wildcard and an empty `values` accepts everything
/// below, so `Platforms` with no children would keep the whole platform tree.
struct SdkEntry {
    names: Vec<&'static str>,
    values: Vec<SdkEntry>,
}

impl SdkEntry {
    fn matches(&self, path: &[&str]) -> bool {
        let Some((first, rest)) = path.split_first() else {
            return true;
        };
        if !self.names.is_empty() && !self.names.iter().any(|name| name == first) {
            return false;
        }
        if self.values.is_empty() {
            return true;
        }
        self.values.iter().any(|value| value.matches(rest))
    }
}

/// Build a node from a `/`-separated path, nesting one node per component.
fn entry(name: Option<&'static str>, values: Vec<SdkEntry>) -> SdkEntry {
    let Some(name) = name else {
        return SdkEntry {
            names: Vec::new(),
            values,
        };
    };
    let mut parts = name.split('/').collect::<Vec<_>>();
    parts.reverse();
    let mut node = SdkEntry {
        names: vec![parts[0]],
        values,
    };
    for part in &parts[1..] {
        node = SdkEntry {
            names: vec![part],
            values: vec![node],
        };
    }
    node
}

/// One `*.platform` subtree: its manifest, SDKs, testing frameworks and libs.
fn platform(name: &'static str) -> SdkEntry {
    entry(
        Some(name),
        vec![
            entry(Some("Info.plist"), Vec::new()),
            entry(
                Some("Developer"),
                vec![
                    entry(Some("SDKs"), Vec::new()),
                    entry(
                        Some("Library"),
                        vec![
                            entry(Some("Frameworks"), Vec::new()),
                            entry(Some("PrivateFrameworks"), Vec::new()),
                        ],
                    ),
                    entry(Some("usr/lib"), Vec::new()),
                ],
            ),
        ],
    )
}

fn wanted_tree() -> &'static SdkEntry {
    static WANTED: OnceLock<SdkEntry> = OnceLock::new();
    WANTED.get_or_init(|| {
        entry(
            Some("Contents/Developer"),
            vec![
                entry(
                    Some("Toolchains/XcodeDefault.xctoolchain/usr/lib"),
                    vec![
                        entry(Some("swift"), Vec::new()),
                        entry(Some("swift_static"), Vec::new()),
                        entry(Some("clang"), Vec::new()),
                    ],
                ),
                entry(
                    Some("Platforms"),
                    vec![
                        platform("iPhoneOS.platform"),
                        platform("MacOSX.platform"),
                        platform("iPhoneSimulator.platform"),
                    ],
                ),
            ],
        )
    })
}

/// The toolchain subtree whose prebuilt modules are dropped.
const PREBUILT_PREFIX: [&str; 7] = [
    "Contents",
    "Developer",
    "Toolchains",
    "XcodeDefault.xctoolchain",
    "usr",
    "lib",
    "swift",
];

/// Whether a file inside Xcode (given as a `/`-separated path relative to the
/// app bundle, as an installer reports it) belongs in the SDK.
pub fn is_wanted(path: &str) -> bool {
    let mut parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    if parts.first() == Some(&".") {
        parts.remove(0);
    }
    if parts.first().is_some_and(|p| p.ends_with(".app")) {
        parts.remove(0);
    }
    if !wanted_tree().matches(&parts) {
        return false;
    }

    // Prebuilt swiftmodules are big, toolchain-specific and not needed to
    // compile: the compiler builds the interfaces it uses.
    if parts.len() >= 10
        && parts[9] == "prebuilt-modules"
        && parts.len() > PREBUILT_PREFIX.len()
        && parts[..PREBUILT_PREFIX.len()] == PREBUILT_PREFIX
    {
        return false;
    }
    true
}

/// `^<prefix>\d+\.\d+\.sdk$`, without a regex dependency.
pub fn is_sdk_name(name: &str, prefix: &str) -> bool {
    let Some(rest) = name
        .strip_prefix(prefix)
        .and_then(|n| n.strip_suffix(".sdk"))
    else {
        return false;
    };
    let Some((major, minor)) = rest.split_once('.') else {
        return false;
    };
    [major, minor]
        .iter()
        .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

/// The versioned SDK directory of a platform, e.g. `iPhoneOS18.2.sdk`.
pub fn sdk_name(dev: &Path, platform: &str, prefix: &str) -> Result<String> {
    let dir = dev.join(format!("Platforms/{platform}.platform/Developer/SDKs"));
    for entry in std::fs::read_dir(&dir)? {
        let name = entry?.file_name();
        let name = name.to_string_lossy();
        if is_sdk_name(&name, prefix) {
            return Ok(name.into_owned());
        }
    }
    Err(Error::msg(format!(
        "Could not find SDK for {platform}/{prefix}"
    )))
}

/// The platforms xtool builds, by the name its SDK commands take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    PhoneOs,
    PhoneSim,
    MacOS,
}

impl Platform {
    pub const ALL: [Platform; 3] = [Platform::PhoneOs, Platform::PhoneSim, Platform::MacOS];

    /// A command's platform name: `iphoneos`, `iphonesimulator`, `macosx`.
    pub fn parse(name: &str) -> Option<Platform> {
        match name {
            "iphoneos" => Some(Self::PhoneOs),
            "iphonesimulator" => Some(Self::PhoneSim),
            "macosx" => Some(Self::MacOS),
            _ => None,
        }
    }

    /// The name a command prints.
    pub fn name(self) -> &'static str {
        match self {
            Self::PhoneOs => "iphoneos",
            Self::PhoneSim => "iphonesimulator",
            Self::MacOS => "macosx",
        }
    }

    /// The `.platform` directory's name inside the bundle.
    pub fn platform_dir(self) -> &'static str {
        match self {
            Self::PhoneOs => "iPhoneOS",
            Self::PhoneSim => "iPhoneSimulator",
            Self::MacOS => "MacOSX",
        }
    }

    /// The triple keys of a platform, as `swift-sdk.json` spells them.
    pub fn triples(self) -> &'static [&'static str] {
        match self {
            Self::PhoneOs => &["arm64-apple-ios"],
            Self::PhoneSim => &["arm64-apple-ios-simulator", "x86_64-apple-ios-simulator"],
            Self::MacOS => &["arm64-apple-macosx", "x86_64-apple-macosx"],
        }
    }
}

/// The SDKs directory of a platform inside a bundle: the pool, where every
/// imported version stands.
fn sdks_dir(bundle: &Path, platform: Platform) -> PathBuf {
    bundle.join(format!(
        "Developer/Platforms/{}.platform/Developer/SDKs",
        platform.platform_dir()
    ))
}

/// (major, minor) of a version like `15.5`, for ordering. A name that parses
/// as nothing sorts first, which is last in a newest-first list.
fn version_key(version: &str) -> (u32, u32) {
    let (major, minor) = version.split_once('.').unwrap_or((version, "0"));
    (major.parse().unwrap_or(0), minor.parse().unwrap_or(0))
}

/// The pool: every versioned SDK a bundle's pool holds for one platform,
/// newest first. A version's tree is a real directory; Xcode's versionless
/// name and the archive's aliases into it name no version of their own.
pub fn versions(bundle: &Path, platform: Platform) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(sdks_dir(bundle, platform))? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !is_sdk_name(&name, platform.platform_dir()) {
            continue;
        }
        let version = name
            .strip_prefix(platform.platform_dir())
            .and_then(|n| n.strip_suffix(".sdk"))
            .unwrap_or_default();
        out.push(version.to_owned());
    }
    out.sort_by_key(|version| std::cmp::Reverse(version_key(version)));
    Ok(out)
}

/// The file naming the version each platform builds with: `selection.json`,
/// beside the bundle. The bundle's `swift-sdk.json` is generated from it, so
/// this file is what a command writes and a rebuilt bundle reads.
pub fn selection_path(bundle: &Path) -> PathBuf {
    bundle
        .parent()
        .map(|p| p.join("selection.json"))
        .unwrap_or_else(|| PathBuf::from("selection.json"))
}

/// The saved selection: a platform's name to the version it builds with. An
/// absent file, or a platform the file omits, builds with the newest version
/// the pool holds.
pub fn read_selection(path: &Path) -> Result<BTreeMap<String, String>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(_) => Ok(BTreeMap::new()),
    }
}

/// The version one platform builds with, as the bundle's triples say: the
/// versioned directory `swift-sdk.json` names.
pub fn active_version(bundle: &Path, platform: Platform) -> Result<String> {
    let file = bundle.join("swift-sdk.json");
    let text = std::fs::read_to_string(&file)
        .map_err(|e| Error::msg(format!("cannot read {}: {e}", file.display())))?;
    let definition: SdkDefinition = serde_json::from_str(&text)
        .map_err(|e| Error::msg(format!("cannot read {}: {e}", file.display())))?;
    for triple in platform.triples() {
        if let Some(entry) = definition.target_triples.get(*triple) {
            let name = Path::new(&entry.sdk_root_path)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if let Some(version) = name
                .strip_prefix(platform.platform_dir())
                .and_then(|n| n.strip_suffix(".sdk"))
            {
                return Ok(version.to_owned());
            }
        }
    }
    Err(Error::msg(format!(
        "the bundle names no {} SDK to build with",
        platform.name()
    )))
}

/// The versioned directory name of a platform's SDK: `MacOSX11.4.sdk`.
fn sdk_name_of(platform: Platform, version: &str) -> String {
    format!("{}{}.sdk", platform.platform_dir(), version)
}

/// Give the base's own SDK its versioned name. An archive keeps an SDK under
/// its versioned name and points the versionless name at it, while a bundle's
/// pool is the other way round: the versionless name is the real directory the
/// install left, and a selection's link owns that name. The base's SDK moves
/// first, taking the version its triple already names, so every pool entry
/// names a version and no SDK is ever pointed at by a link to itself.
fn normalize_base(bundle: &Path, platform: Platform) -> Result<()> {
    let dir = sdks_dir(bundle, platform);
    let name = sdk_name_of(platform, &active_version(bundle, platform)?);
    let versionless = dir.join(format!("{}.sdk", platform.platform_dir()));
    // A link is what a normalized pool has; only a real directory is a base's
    // own SDK in need of a name.
    if !std::fs::symlink_metadata(&versionless).is_ok_and(|m| m.is_dir()) {
        return Ok(());
    }
    // The archive's alias into the base's SDK stands where its data goes.
    let _ = std::fs::remove_file(dir.join(&name));
    std::fs::rename(&versionless, dir.join(&name))?;
    symlink(&versionless, &name)
}

/// Re-apply the saved choice to a bundle. `xtool sdk install` and `update`
/// write a fresh `swift-sdk.json`, and the choice belongs to the pool, not to
/// the build that made it: a rebuilt bundle answers with the version the user
/// named. A version the rebuilt bundle does not hold is no choice, and its
/// platform follows the pool's newest.
pub fn apply_saved_selection(bundle: &Path) -> Result<()> {
    let path = selection_path(bundle);
    if !path.is_file() {
        // No choice was made. A pool that kept imported versions across a
        // reinstall is still brought to one shape: every version under its
        // own name, the newest building.
        let imported = Platform::ALL
            .iter()
            .any(|p| versions(bundle, *p).is_ok_and(|pool| !pool.is_empty()));
        if imported {
            apply_selection(bundle, &BTreeMap::new())?;
        }
        return Ok(());
    }
    let selection = read_selection(&path)?;
    let mut kept = BTreeMap::new();
    for platform in Platform::ALL {
        let wanted = selection.get(platform.name()).filter(|version| {
            versions(bundle, platform).is_ok_and(|pool| pool.iter().any(|v| v == *version))
        });
        if let Some(version) = wanted {
            kept.insert(platform.name().to_owned(), version.clone());
        }
    }
    apply_selection(bundle, &kept)
}

/// Point a bundle's triples and versionless links at the version the selection
/// names — the pool's newest when it names none. Every reader follows: xcrun's
/// `--show-sdk-path`, the build's `-isysroot`, and the scripts that name
/// `MacOSX.sdk` with no version at all.
pub fn apply_selection(bundle: &Path, selection: &BTreeMap<String, String>) -> Result<()> {
    let file = bundle.join("swift-sdk.json");
    let text = std::fs::read_to_string(&file)
        .map_err(|e| Error::msg(format!("cannot read {}: {e}", file.display())))?;
    let mut definition: SdkDefinition = serde_json::from_str(&text)
        .map_err(|e| Error::msg(format!("cannot read {}: {e}", file.display())))?;
    for platform in Platform::ALL {
        // A selection's link owns the versionless name, so the base's own SDK
        // moves to its versioned name before anything is pointed at it.
        normalize_base(bundle, platform)?;
        let pool = versions(bundle, platform)?;
        let version = match selection.get(platform.name()) {
            Some(version) if pool.iter().any(|v| v == version) => version.clone(),
            Some(version) => {
                return Err(Error::msg(format!(
                    "no {}{} SDK in the bundle: import it, or pick one of {}",
                    platform.platform_dir(),
                    version,
                    pool.join(", ")
                )));
            }
            None => pool
                .first()
                .cloned()
                .ok_or_else(|| Error::msg(format!("the bundle has no {} SDK", platform.name())))?,
        };
        let sdk = sdk_name_of(platform, &version);
        let prefix = format!(
            "Developer/Platforms/{}.platform/Developer/SDKs/",
            platform.platform_dir()
        );
        for triple in platform.triples() {
            if let Some(entry) = definition.target_triples.get_mut(*triple) {
                entry.sdk_root_path = format!("{prefix}{sdk}");
                // The first search path is the SDK's own swift libraries. A
                // version that ships none, an 11-era macOS SDK among them,
                // keeps the list the bundle was built with.
                if let Some(first) = entry.library_search_paths.first_mut() {
                    if sdks_dir(bundle, platform)
                        .join(&sdk)
                        .join("usr/lib/swift")
                        .is_dir()
                    {
                        *first = format!("{prefix}{sdk}/usr/lib/swift");
                    }
                }
            }
        }
        // Xcode keeps the versionless name beside the versioned directories;
        // scripts read it, so it names the active version.
        let link = sdks_dir(bundle, platform).join(format!("{}.sdk", platform.platform_dir()));
        symlink(&link, &sdk)?;
    }
    std::fs::write(&file, serde_json::to_vec(&definition)?)?;
    Ok(())
}

/// Move the SDK versions an installed bundle's pool holds into a new bundle
/// that does not have them, so a reinstall keeps what was imported: the old
/// bundle is removed after. The new bundle's own version stays its own.
pub fn carry_pool(old: &Path, new: &Path) -> Result<Vec<String>> {
    let mut kept = Vec::new();
    for platform in Platform::ALL {
        let to = sdks_dir(new, platform);
        if !to.is_dir() {
            continue;
        }
        let base = active_version(new, platform).ok();
        let present = versions(new, platform).unwrap_or_default();
        for version in versions(old, platform).unwrap_or_default() {
            if base.as_deref() == Some(version.as_str()) || present.contains(&version) {
                continue;
            }
            let name = sdk_name_of(platform, &version);
            let target = to.join(&name);
            if std::fs::symlink_metadata(&target).is_ok() {
                continue;
            }
            std::fs::rename(sdks_dir(old, platform).join(&name), &target)?;
            kept.push(name);
        }
    }
    Ok(kept)
}

/// Make one imported version the active one, and record the choice: the saved
/// selection is what `xtool sdk install` re-applies to a rebuilt bundle.
pub fn use_version(bundle: &Path, platform: Platform, version: &str) -> Result<()> {
    let mut selection = read_selection(&selection_path(bundle))?;
    selection.insert(platform.name().to_owned(), version.to_owned());
    apply_selection(bundle, &selection)?;
    std::fs::write(
        selection_path(bundle),
        serde_json::to_vec_pretty(&selection)?,
    )?;
    Ok(())
}

/// The SDK trees one Xcode adds to a bundle's pool.
pub struct Importer<'a> {
    pub input: Input,
    pub bundle: &'a Path,
    pub platforms: &'a [Platform],
}

impl Importer<'_> {
    /// Lay the selected platforms' SDK trees beside the bundle's own, keeping
    /// every version: the pool grows, it is never replaced. The bundle's
    /// toolchain, toolset, macros and test frameworks stay its own — an import
    /// adds SDKs, never a compiler — and which version is active does not
    /// change. An archive's members stream through [`crate::xip`] and only the
    /// wanted trees are written, so a 10 GB Xcode adds its own gigabytes to
    /// the disk, not its archive's.
    pub fn import(&self) -> Result<Vec<(Platform, Vec<String>)>> {
        if !self.bundle.join("swift-sdk.json").is_file() {
            return Err(Error::msg(
                "no Darwin SDK is installed to import into; run `xtool sdk install <Xcode.xip>` first",
            ));
        }
        let app: PathBuf;
        let mut stage: Option<PathBuf> = None;
        match &self.input {
            Input::App(path) => app = path.clone(),
            Input::Xip(archive) | Input::Dmg(archive) => {
                let dir = paths::cache()?.join("import-stage");
                let _ = std::fs::remove_dir_all(&dir);
                std::fs::create_dir_all(&dir)?;
                let wanted = |name: &str| self.wanted(name) || crate::ddistore::is_member(name);
                let shown = |label: &'static str| {
                    move |done: u64, total: u64| {
                        if let Some(percent) =
                            done.checked_mul(100).and_then(|n| n.checked_div(total))
                        {
                            print!("\r[Extracting {label}] {percent}%");
                        }
                    }
                };
                let names = match &self.input {
                    Input::Dmg(_) => {
                        crate::dmg::extract_matching(archive, &dir, &wanted, shown("DMG"))?
                    }
                    _ => crate::xip::extract_matching(archive, &dir, &wanted, shown("XIP"))?,
                };
                println!();
                let mut apps = names
                    .iter()
                    .filter_map(|name| name.split('/').next())
                    .filter(|first| first.ends_with(".app"))
                    .collect::<Vec<_>>();
                apps.sort_unstable();
                apps.dedup();
                app = match apps.len() {
                    1 => dir.join(apps[0]),
                    0 => {
                        return Err(Error::msg(
                            "Unrecognized archive layout (Xcode.app not found)",
                        ))
                    }
                    _ => {
                        return Err(Error::msg(
                            "Unrecognized archive layout (multiple apps found)",
                        ))
                    }
                };
                stage = Some(dir);
            }
        }
        // The developer images of the same Xcode go to xtool's store.
        match crate::ddistore::harvest_app(&app) {
            Ok(found) if !found.is_empty() => {
                println!("[Developer images] {}", found.describe());
            }
            Ok(_) => {}
            Err(e) => println!("[Developer images] not stored: {e}"),
        }
        let mut imported = Vec::new();
        for platform in self.platforms {
            // The base's own SDK sits under the versionless name, where a
            // selection's link belongs: it moves to its versioned name first.
            normalize_base(self.bundle, *platform)?;
            let source = app.join(format!(
                "Contents/Developer/Platforms/{}.platform/Developer/SDKs",
                platform.platform_dir()
            ));
            if !source.is_dir() {
                if let Some(stage) = stage {
                    std::fs::remove_dir_all(&stage)?;
                }
                return Err(Error::msg(format!(
                    "{} names no {} SDK",
                    app.display(),
                    platform.name()
                )));
            }
            copy_sdks(&source, &sdks_dir(self.bundle, *platform), *platform)?;
            let pool = versions(self.bundle, *platform)?;
            for version in &pool {
                settings_json_from_plist(
                    &sdks_dir(self.bundle, *platform).join(sdk_name_of(*platform, version)),
                )?;
            }
            imported.push((*platform, pool));
        }
        if let Some(stage) = stage {
            println!("[Cleaning up]");
            std::fs::remove_dir_all(&stage)?;
        }
        Ok(imported)
    }

    /// The archive members an import writes: one platform's SDK trees, which
    /// [`is_wanted`] already bounds, named by their path in the archive.
    fn wanted(&self, name: &str) -> bool {
        is_wanted(name)
            && self.platforms.iter().any(|p| {
                inside_developer(name).starts_with(&format!(
                    "Contents/Developer/Platforms/{}.platform/Developer/SDKs/",
                    p.platform_dir()
                ))
            })
    }
}

/// The path inside the app bundle, with the archive's `Xcode.app/` prefix gone
/// — the name [`is_wanted`] reads.
fn inside_developer(name: &str) -> &str {
    match name.split_once('/') {
        Some((first, rest)) if first.ends_with(".app") => rest,
        _ => name,
    }
}

/// Lay one source's SDKs directory into the pool. The pool's top level names
/// versions: a versioned tree is copied whole, a source's versionless real
/// directory — an older Xcode's own SDK, which its alias names — is copied
/// under the version that alias spells, and links, which are a source's own
/// aliases, stay behind. A version the pool holds is not written twice. Inside
/// a version the tree is kept as it is, links included.
fn copy_sdks(source: &Path, dest: &Path, platform: Platform) -> Result<()> {
    std::fs::create_dir_all(dest)?;
    let mut to_do = vec![(source.to_path_buf(), PathBuf::new())];
    while let Some((dir, inside)) = to_do.pop() {
        for child in std::fs::read_dir(&dir)? {
            let child = child?;
            let rel = match inside.as_os_str().is_empty() {
                true => match top_level_name(source, &child, platform) {
                    Some(name) => PathBuf::from(name),
                    None => continue,
                },
                false => inside.join(child.file_name()),
            };
            let target = dest.join(&rel);
            let kind = child.file_type()?;
            if inside.as_os_str().is_empty() && std::fs::symlink_metadata(&target).is_ok() {
                continue;
            }
            if kind.is_dir() {
                std::fs::create_dir_all(&target)?;
                to_do.push((child.path(), rel));
            } else if kind.is_symlink() {
                std::os::unix::fs::symlink(std::fs::read_link(child.path())?, &target)?;
            } else {
                std::fs::copy(child.path(), &target)?;
            }
        }
    }
    Ok(())
}

/// The pool's name for a source's top-level entry, if it has one: a versioned
/// tree keeps its name, and a versionless real directory takes the version
/// the source's alias spells for it. A link is the source's own alias, and any
/// other name is no version at all.
fn top_level_name(
    source: &Path,
    child: &std::fs::DirEntry,
    platform: Platform,
) -> Option<std::ffi::OsString> {
    let kind = child.file_type().ok()?;
    let name = child.file_name();
    let text = name.to_string_lossy();
    let versionless = format!("{}.sdk", platform.platform_dir());
    if kind.is_dir() {
        if is_sdk_name(&text, platform.platform_dir()) {
            return Some(name);
        }
        if text != versionless {
            return None;
        }
        // An older Xcode keeps its SDK real under the versionless name and
        // points its versioned name at it; the version lives in the alias.
        for sibling in std::fs::read_dir(source).ok()? {
            let sibling = sibling.ok()?;
            if !sibling.file_type().ok()?.is_symlink()
                || sibling.file_name().to_string_lossy() == versionless
            {
                continue;
            }
            let target = std::fs::read_link(sibling.path()).ok()?;
            if target.file_name().and_then(|n| n.to_str()) != Some(versionless.as_str()) {
                continue;
            }
            let text = sibling.file_name().to_string_lossy().into_owned();
            if is_sdk_name(&text, platform.platform_dir()) {
                return Some(sibling.file_name());
            }
        }
        return None;
    }
    kind.is_file().then(|| child.file_name())
}

/// The iPhoneOS SDK directory inside a Darwin SDK bundle: the directory to
/// hand to a compiler as `--sdk`/`-isysroot`.
pub fn iphoneos_sdk(bundle: &Path) -> Result<PathBuf> {
    let dev = bundle.join("Developer");
    let name = sdk_name(&dev, "iPhoneOS", "iPhoneOS")?;
    Ok(dev.join(format!("Platforms/iPhoneOS.platform/Developer/SDKs/{name}")))
}

/// What a build reads from an installed Darwin SDK bundle for one triple: the
/// SDK directory, the Swift resources and the search paths the bundle's
/// `swift-sdk.json` declares, plus the linker its `toolset.json` names. SwiftPM
/// reads the same files for `--swift-sdk`; a build that drives the compilers by
/// hand has to read them too.
pub struct SdkPaths {
    /// The bundle directory.
    pub bundle: PathBuf,
    /// The SDK directory, for `-sdk` and `-isysroot`.
    pub sdk: PathBuf,
    /// The bundle's Swift resources, for `-resource-dir`.
    pub swift_resources: PathBuf,
    /// Include directories the bundle declares, for `-I`.
    pub includes: Vec<PathBuf>,
    /// Library directories the bundle declares, for `-L`.
    pub libraries: Vec<PathBuf>,
    /// The toolset's binaries, for `-tools-directory`.
    pub tools_dir: PathBuf,
    /// The toolset's linker, for swiftc's `-ld-path`.
    pub linker: Option<PathBuf>,
    /// The linker's ld64 version when it is Apple's ld64, for clang's
    /// `-mlinker-version`: the driver picks the flags it passes by it.
    pub linker_version: Option<String>,
    /// The toolset's librarian, for archiving a static library.
    pub librarian: Option<PathBuf>,
    /// The platform's clang runtime, for a clang whose own resource directory
    /// carries no Darwin libraries.
    pub runtime: Option<PathBuf>,
    /// The platform's macro plugins, as the plugin path and server pair
    /// SwiftBuild's Swift jobs get: `#Preview`, `@State` and friends answer
    /// from the bundle's macro server, which a driver's own toolchain does
    /// not carry.
    pub macro_plugins: Option<(PathBuf, PathBuf)>,
}

impl SdkPaths {
    /// Read the bundle's `swift-sdk.json` for one target triple. The bundle
    /// registers an SDK per platform (`arm64-apple-ios`); a build's triple
    /// carries the deployment target on the end, which the bundle does not know.
    pub fn for_triple(bundle: &Path, triple: &str) -> Result<SdkPaths> {
        let file = bundle.join("swift-sdk.json");
        let text = std::fs::read_to_string(&file)
            .map_err(|e| Error::msg(format!("cannot read {}: {e}", file.display())))?;
        let value: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| Error::msg(format!("cannot read {}: {e}", file.display())))?;
        let key = sdk_key(triple);
        let entry = value
            .get("targetTriples")
            .and_then(|triples| triples.get(key.as_str()))
            .ok_or_else(|| Error::msg(format!("{} has no SDK for {key}", bundle.display())))?;
        let joined = |name: &str| {
            entry
                .get(name)
                .and_then(|v| v.as_str())
                .map(|path| bundle.join(path))
        };
        let list = |name: &str| {
            entry
                .get(name)
                .and_then(|v| v.as_array())
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| item.as_str())
                        .map(|path| bundle.join(path))
                        .collect()
                })
                .unwrap_or_default()
        };
        let mut sdk = joined("sdkRootPath")
            .ok_or_else(|| Error::msg(format!("{} names no sdkRootPath", file.display())))?;
        let swift_resources = joined("swiftResourcesPath")
            .ok_or_else(|| Error::msg(format!("{} names no swiftResourcesPath", file.display())))?;
        let toolset = entry
            .get("toolsetPaths")
            .and_then(|v| v.as_array())
            .and_then(|items| items.first())
            .and_then(|item| item.as_str())
            .map(|path| bundle.join(path));
        let (tools_dir, linker, librarian) = match toolset {
            Some(toolset) => toolset_paths(&toolset),
            None => (bundle.join("toolset/bin"), None, None),
        };
        // The platform's clang runtime, in the Xcode copy the bundle owns.
        // Its version directory is not named in the metadata, so it is read
        // from disk.
        let runtime = clang_runtime(&key).and_then(|name| {
            let clang = swift_resources.parent()?.join("clang");
            std::fs::read_dir(&clang)
                .ok()?
                .flatten()
                .map(|version| version.path().join("lib/darwin").join(name))
                .find(|path| path.is_file())
        });
        // The bundle's macro plugins, as the pair SwiftBuild gives its Swift
        // jobs: the plugin directory and its server, both under the platform
        // the SDK sits in.
        let macro_plugins = sdk
            .parent()
            .and_then(Path::parent)
            .and_then(Path::parent)
            .and_then(|platform| {
                let server = platform.join("Developer/usr/bin/swift-plugin-server");
                let plugins = platform.join("Developer/usr/lib/swift/host/plugins");
                (server.is_file() && plugins.is_dir()).then_some((plugins, server))
            });
        // Keep the Linux toolset/runtime overlays from the installed bundle,
        // while compiling against the explicitly selected developer tree.
        if let Some(developer) = crate::developer::selected_dir()? {
            let default = std::fs::canonicalize(bundle.join("Developer")).ok();
            if default.as_ref() != Some(&developer) {
                let platform = Platform::ALL
                    .into_iter()
                    .find(|p| p.triples().contains(&key.as_str()))
                    .ok_or_else(|| Error::msg(format!("no developer SDK platform for {key}")))?;
                sdk = crate::developer::sdk_path(&developer, platform)?;
            }
        }
        Ok(SdkPaths {
            bundle: bundle.to_path_buf(),
            sdk,
            swift_resources,
            includes: list("includeSearchPaths"),
            libraries: list("librarySearchPaths"),
            tools_dir,
            linker,
            linker_version: None,
            librarian,
            runtime,
            macro_plugins,
        })
    }

    /// The paths of a build for a 32-bit architecture: the bundle's tools,
    /// an SDK from the pool that carries `arch`, and Apple's ld64 to link.
    /// The bundle's Swift libraries and its compiler-rt are arm64 only, and
    /// no Swift builds for these devices, so none of them is named.
    pub fn for_arch(
        bundle: &Path,
        arch: &str,
        version: Option<&str>,
        ld64: &crate::ld64::Ld64,
    ) -> Result<SdkPaths> {
        let mut paths = SdkPaths::for_triple(bundle, crate::toolchain::IOS_TRIPLE)?;
        paths.sdk = sdk_for_arch(bundle, arch, version, ld64.tapi)?;
        settings_json_from_plist(&paths.sdk)?;
        paths.linker = Some(ld64.path.clone());
        paths.linker_version = Some(ld64.version.clone());
        paths.includes.clear();
        paths.libraries.clear();
        paths.runtime = None;
        paths.macro_plugins = None;
        Ok(paths)
    }
}

/// How an SDK's libraries describe themselves to a linker: real Mach-O stub
/// libraries (every iPhoneOS SDK through 8.x), or `.tbd` text stubs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stubs {
    MachO,
    Tbd,
}

/// The architectures an SDK links for, and the form of its stubs, as its
/// libSystem says.
pub fn sdk_archs(sdk: &Path) -> Option<(Vec<String>, Stubs)> {
    let lib = sdk.join("usr/lib");
    if let Ok(bytes) = std::fs::read(lib.join("libSystem.B.dylib")) {
        return Some((crate::macho::fat_arch_names(&bytes), Stubs::MachO));
    }
    let text = std::fs::read_to_string(lib.join("libSystem.tbd"))
        .or_else(|_| std::fs::read_to_string(lib.join("libSystem.B.tbd")))
        .ok()?;
    Some((tbd_archs(&text), Stubs::Tbd))
}

/// A `.tbd`'s architectures: `archs: [ armv7, arm64 ]` up to v3, `targets:
/// [ armv7-ios, arm64-ios ]` from v4, on the first document's line.
fn tbd_archs(text: &str) -> Vec<String> {
    let Some(line) = text.lines().find_map(|line| {
        let line = line.trim_start();
        line.strip_prefix("archs:")
            .or_else(|| line.strip_prefix("targets:"))
    }) else {
        return Vec::new();
    };
    let mut archs: Vec<String> = line
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .split(',')
        .map(|word| word.trim())
        .filter(|word| !word.is_empty())
        .map(|word| word.split('-').next().unwrap_or(word).to_owned())
        .collect();
    archs.dedup();
    archs
}

/// Give an SDK the `SDKSettings.json` clang reads its version from. SDKs
/// before Xcode 11 carry only `SDKSettings.plist`, and a clang without the
/// JSON records the deployment target as the SDK version in every binary it
/// links. The JSON is the plist's own keys.
pub fn settings_json_from_plist(sdk: &Path) -> Result<()> {
    let json = sdk.join("SDKSettings.json");
    let plist = sdk.join("SDKSettings.plist");
    if json.exists() || !plist.is_file() {
        return Ok(());
    }
    let value = plist::Value::from_file(&plist)
        .map_err(|e| Error::msg(format!("cannot read {}: {e}", plist.display())))?;
    let Some(dict) = value.as_dictionary() else {
        return Ok(());
    };
    let text = |key: &str| dict.get(key).and_then(|v| v.as_string()).map(str::to_owned);
    let Some(version) = text("Version") else {
        return Ok(());
    };
    let mut out = serde_json::Map::new();
    out.insert("Version".into(), version.clone().into());
    out.insert(
        "MaximumDeploymentTarget".into(),
        text("MaximumDeploymentTarget")
            .unwrap_or_else(|| format!("{version}.99"))
            .into(),
    );
    for key in ["CanonicalName", "DisplayName", "MinimalDisplayName"] {
        if let Some(value) = text(key) {
            out.insert(key.into(), value.into());
        }
    }
    std::fs::write(&json, serde_json::to_vec_pretty(&out)?)?;
    Ok(())
}

/// Does an SDK whose stubs name `archs` link `arch`? An arm64 image links
/// against arm64e stubs, which are all a current SDK lists.
fn carries(archs: &[String], arch: &str) -> bool {
    archs
        .iter()
        .any(|a| a == arch || (arch == "arm64" && a.starts_with("arm64e")))
}

/// A pool iPhoneOS version's architectures, for a listing: `armv7 armv7s`,
/// or `arm64 arm64e` for a current SDK, whose stubs name arm64e variants.
pub fn sdk_for_listing(bundle: &Path, version: &str) -> Option<String> {
    let sdk = sdks_dir(bundle, Platform::PhoneOs).join(sdk_name_of(Platform::PhoneOs, version));
    let (archs, _) = sdk_archs(&sdk)?;
    let mut shown: Vec<String> = Vec::new();
    if carries(&archs, "arm64") && !archs.iter().any(|a| a == "arm64") {
        shown.push("arm64".to_owned());
    }
    for arch in archs {
        let arch = arch.split('.').next().unwrap_or(&arch).to_owned();
        if !shown.contains(&arch) {
            shown.push(arch);
        }
    }
    (!shown.is_empty()).then(|| shown.join(" "))
}

#[cfg(test)]
mod arch_tests {
    use super::*;

    #[test]
    fn tbd_stubs_name_their_architectures_either_way() {
        assert_eq!(
            tbd_archs("--- !tapi-tbd-v3\narchs: [ armv7, armv7s, arm64 ]\n"),
            ["armv7", "armv7s", "arm64"]
        );
        assert_eq!(
            tbd_archs("--- !tapi-tbd\ntbd-version: 4\ntargets:  [ arm64e-ios, arm64e.x1-ios ]\n"),
            ["arm64e", "arm64e.x1"]
        );
    }

    #[test]
    fn arm64_links_against_arm64e_stubs_and_armv7_against_its_own() {
        let current = vec!["arm64e".to_owned()];
        assert!(carries(&current, "arm64"));
        assert!(!carries(&current, "armv7"));
        let old = vec!["armv7".to_owned(), "armv7s".to_owned()];
        assert!(carries(&old, "armv7"));
        assert!(!carries(&old, "arm64"));
    }

    #[test]
    fn a_universal_stub_names_its_slices() {
        let mut fat = vec![0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 2];
        for (cpu, sub) in [(12u32, 9u32), (12, 11)] {
            fat.extend_from_slice(&cpu.to_be_bytes());
            fat.extend_from_slice(&sub.to_be_bytes());
            fat.extend_from_slice(&[0; 12]);
        }
        assert_eq!(crate::macho::fat_arch_names(&fat), ["armv7", "armv7s"]);
    }
}

/// The pool's iPhoneOS SDK for a 32-bit build: `version` when one is named,
/// else the newest that carries `arch` and has stubs the linker reads.
pub fn sdk_for_arch(
    bundle: &Path,
    arch: &str,
    version: Option<&str>,
    tapi: bool,
) -> Result<PathBuf> {
    let platform = Platform::PhoneOs;
    let pool = versions(bundle, platform)?;
    let path_of = |v: &str| sdks_dir(bundle, platform).join(sdk_name_of(platform, v));
    if let Some(version) = version {
        if !pool.iter().any(|v| v == version) {
            return Err(Error::msg(format!(
                "no iPhoneOS{version} SDK in the pool ({}); add it with `xtool sdk import`",
                pool.join(", ")
            )));
        }
        let sdk = path_of(version);
        let Some((archs, stubs)) = sdk_archs(&sdk) else {
            return Err(Error::msg(format!(
                "cannot read the libraries of {}",
                sdk.display()
            )));
        };
        if !carries(&archs, arch) {
            return Err(Error::msg(format!(
                "the iPhoneOS{version} SDK carries no {arch}: it has {}",
                archs.join(", ")
            )));
        }
        if stubs == Stubs::Tbd && !tapi {
            return Err(Error::msg(format!(
                "the iPhoneOS{version} SDK keeps its libraries as .tbd stubs, and this ld64 was \
                 built without TAPI; use an SDK from Xcode 6 or older, such as Xcode 4.6.3's 6.1"
            )));
        }
        return Ok(sdk);
    }
    for version in &pool {
        let sdk = path_of(version);
        if let Some((archs, stubs)) = sdk_archs(&sdk) {
            if carries(&archs, arch) && (stubs == Stubs::MachO || tapi) {
                return Ok(sdk);
            }
        }
    }
    Err(Error::msg(format!(
        "no iPhoneOS SDK in the pool carries {arch} ({}); import one from an older Xcode, \
         such as `xtool sdk import Xcode_4.6.3.dmg --sdk iphoneos`",
        pool.join(", ")
    )))
}

/// The compiler-rt library of an SDK key, named the way compiler-rt names it.
fn clang_runtime(key: &str) -> Option<&'static str> {
    let simulator = key.ends_with("-simulator");
    match (key.split('-').nth(2), simulator) {
        (Some("ios"), false) => Some("libclang_rt.ios.a"),
        (Some("ios"), true) => Some("libclang_rt.iossim.a"),
        (Some("macosx"), false) => Some("libclang_rt.osx.a"),
        _ => None,
    }
}

/// The bundle key a target triple is registered under. The OS version is a
/// per-build choice, so `arm64-apple-ios17.0` reads the `arm64-apple-ios` SDK.
fn sdk_key(triple: &str) -> String {
    let mut parts: Vec<&str> = triple.split('-').collect();
    if let Some(os) = parts.get_mut(2) {
        let cut = os.find(|c: char| c.is_ascii_digit()).unwrap_or(os.len());
        *os = &os[..cut];
    }
    parts.join("-")
}

/// The toolset's binary directory, linker and librarian, from its JSON. A
/// toolset that cannot be read names no tools; the driver's own defaults then
/// build and archive.
fn toolset_paths(toolset: &Path) -> (PathBuf, Option<PathBuf>, Option<PathBuf>) {
    let text = std::fs::read_to_string(toolset).unwrap_or_default();
    let value: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
    let dir = toolset.parent().unwrap_or(Path::new(""));
    let root = value
        .get("rootPath")
        .and_then(|v| v.as_str())
        .map(|path| dir.join(path))
        .unwrap_or_else(|| dir.join("bin"));
    let named = |key: &str| {
        value
            .get(key)
            .and_then(|tool| tool.get("path"))
            .and_then(|path| path.as_str())
            .map(|path| root.join(path))
            .filter(|path| path.is_file())
    };
    let linker = named("linker");
    let librarian = named("librarian");
    (root, linker, librarian)
}

/// The `swift-sdk.json` payload: one SDK root per target triple.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Triple {
    sdk_root_path: String,
    include_search_paths: Vec<String>,
    library_search_paths: Vec<String>,
    swift_resources_path: String,
    swift_static_resources_path: String,
    toolset_paths: Vec<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SdkDefinition {
    schema_version: String,
    target_triples: BTreeMap<String, Triple>,
}

/// `info.json`, verbatim: declares the artifact bundle and the hosts it works on.
const INFO_JSON: &str = r#"{
    "schemaVersion": "1.0",
    "artifacts": {
        "darwin": {
            "type": "swiftSDK",
            "version": "0.0.1",
            "variants": [
                {
                    "path": ".",
                    "supportedTriples": ["aarch64-unknown-linux-gnu", "x86_64-unknown-linux-gnu"]
                }
            ]
        }
    }
}"#;

/// `toolset.json`: the LLVM linker and librarian, and the flags Swift needs.
///
/// Swift's swift-build backend assumes an Apple-flavoured librarian for Apple
/// platforms, and accepts `llvm-lib` when it is named explicitly.
/// The Swift runtime and overlay dylibs a Mach-O link needs. Swift objects
/// carry their needs as autolink metadata, which the bundle's `ld64.lld`
/// ignores for iOS, so every Swift link names the libraries itself.
const SWIFT_LINK_LIBRARIES: [&str; 16] = [
    "swiftCore",
    "swift_Concurrency",
    "swiftDispatch",
    "swiftFoundation",
    "swiftDarwin",
    "swiftObjectiveC",
    "swiftos",
    "swiftXPC",
    "swift_StringProcessing",
    "swift_RegexParser",
    "swiftObservation",
    "swiftSynchronization",
    "swiftDistributed",
    "swift_DarwinFoundation1",
    "swift_DarwinFoundation2",
    "swift_DarwinFoundation3",
];

/// The Swift runtime and overlay libraries a Mach-O Swift link needs, for
/// the links that run outside SwiftPM's toolset: xkit's own app-target links
/// give the Swift objects a runtime no toolset file named them.
pub fn swift_link_libraries() -> &'static [&'static str] {
    &SWIFT_LINK_LIBRARIES
}

/// The libraries as JSON array elements. With `xlinker` each `-l` is wrapped
/// so a Swift driver passes it to the linker.
fn link_options(xlinker: bool) -> String {
    SWIFT_LINK_LIBRARIES
        .iter()
        .map(|l| {
            if xlinker {
                format!("-Xlinker, \"-l{l}\"")
            } else {
                format!("\"-l{l}\"")
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
        .replace("-Xlinker, ", "\"-Xlinker\", ")
}

/// The package name every module of a package build carries. `package`-scoped
/// code — swift-protobuf's `FieldTag`, swift-collections' internals — compiles
/// only when the compiler knows the package the module belongs to. The name
/// rides the `swift build` command line as `-Xswiftc` flags (xcodebuild's
/// package build): swift-build's job builder drops a toolset's
/// `-Xfrontend -package-name` payload before the compile, measured on the
/// swift-build backend, so the toolset is not the channel. Every package
/// carries one name: a SwiftPM build sees only the package it builds, so the
/// name answers package scope inside a package and never across a boundary
/// that real code respects.
pub const SWIFT_PACKAGE_NAME: &str = "xtool-package";

/// The toolset for the SwiftPM build, with the Swift libraries expanded.
fn toolset_json() -> String {
    TOOLSET_JSON
        .replace("{LINK_LIBS}", &link_options(false))
        .replace("{XLINKER_LIBS}", &link_options(true))
        .replace("{PACKAGE_NAME}", SWIFT_PACKAGE_NAME)
}

/// The toolset for the swift-build backend.
fn toolset_swb_json() -> String {
    TOOLSET_SWB_JSON
        .replace("{LINK_LIBS}", &link_options(false))
        .replace("{XLINKER_LIBS}", &link_options(true))
}

///
/// The compiler is named by path so SwiftBuild runs this bin's `swiftc`: a
/// driver resolves the tools it runs - `swift-frontend` above all - beside
/// the compiler it runs, and the bin carries the Swift toolchain's binaries
/// as links, and a Mach-O-reading `swift-autolink-extract` in place of the
/// host's ELF-only one, which stops on a Mach-O object.
const TOOLSET_JSON: &str = r#"{
    "schemaVersion": "1.0",
    "rootPath": "toolset/bin",
    "linker": {
        "path": "ld64.lld",
        "extraCLIOptions": [{LINK_LIBS}]
    },
    "librarian": {
        "path": "llvm-lib"
    },
    "swiftCompiler": {
        "path": "swiftc",
        "extraCLIOptions": [
            "-Xfrontend", "-enable-cross-import-overlays",
            "-package-name", "{PACKAGE_NAME}",
            "-use-ld=lld",
            {XLINKER_LIBS}
        ]
    }
}"#;

/// Apple's SDK headers use the Apple-clang built-in keywords `__int8_t` …
/// `__uint64_t` — plain identifiers for the open-source clang, which then fails
/// to compile those headers. The shim carries these typedefs, and the builder
/// puts it in the SDK's `usr/include` and makes every SDK header that uses a
/// keyword include it: a clang module build compiles the SDK's headers on its
/// own, ignoring the main unit's force-includes, so the shim travels with the
/// headers.
///
/// The 64-bit names are `long long`, which is what the platform's
/// machine/_types.h (`arm/_types.h`, `i386/_types.h`) defines on every Apple
/// architecture. Apple's clang lets a header shadow the builtin keyword; the
/// open-source clang's builtin is `long`, and a header typedef that redefines
/// it with a different type is a hard error - the shim must agree with the
/// headers it is included by, and a redefinition of an identical typedef is
/// legal.
const CLANG_COMPAT_HEADER: &str = r#"/* Generated by xtool. Reproduces the Apple-clang __intN_t keywords for the
 * open-source clang, which sees them as unknown identifiers. The SDK headers
 * that use one include this file. */
#ifndef TOOLCHAIN_INTN_TYPES
#define TOOLCHAIN_INTN_TYPES
typedef signed char __int8_t;
typedef unsigned char __uint8_t;
typedef short __int16_t;
typedef unsigned short __uint16_t;
typedef int __int32_t;
typedef unsigned int __uint32_t;
typedef long long __int64_t;
typedef unsigned long long __uint64_t;
#endif
"#;

/// The same toolset for the swift-build system, which resolves `-use-ld`
/// itself (and gets it wrong before Swift 6.4). It carries no package name.
/// The extras reach the swift-frontend command as `-Xfrontend` payloads
/// (measured: `-enable-cross-import-overlays` arrives), and swift-build's
/// job builder drops a payload naming a value-taking flag -
/// `-Xfrontend -package-name -Xfrontend xtool-package` was measured absent
/// from the compile's command. The name rides the `swift build` command
/// line as `-Xswiftc` flags instead; see [`SWIFT_PACKAGE_NAME`].
const TOOLSET_SWB_JSON: &str = r#"{
    "schemaVersion": "1.0",
    "rootPath": "toolset/bin",
    "linker": {
        "path": "ld64.lld",
        "extraCLIOptions": [{LINK_LIBS}]
    },
    "librarian": {
        "path": "llvm-lib"
    },
    "swiftCompiler": {
        "path": "swiftc",
        "extraCLIOptions": [
            "-Xfrontend", "-enable-cross-import-overlays",
            {XLINKER_LIBS}
        ]
    }
}"#;

/// `bin/ld64.lld`.
///
/// `lld` has no `-r` (merge object files into one), which Swift's swift-build
/// backend uses to combine per-file Mach-Os into a module, so this trampoline
/// intercepts `-r` and builds a static archive with `llvm-lib` instead, which
/// the librarian downstream flattens back into objects. Xcode names the
/// objects with `-filelist`; SwiftPM's driver names them on the command line,
/// and both are accepted.
///
/// It also translates the way a driver says "link for this OS version". clang
/// passes ld64's legacy `-iphoneos_version_min 11.0.0`, which lld's Mach-O
/// port does not know: it requires `-platform_version ios 11.0.0 27.1` and
/// fails the link without it. This file is the one place that knows the linker
/// behind it is lld, and it is where a `-fuse-ld=<this file>` driver can be
/// corrected - Swift's own driver already passes `-platform_version`, so
/// SwiftPM links, which work today, pass through untouched.
const LD64_TRAMPOLINE: &str = r#"#!/bin/sh

set -eu

case "$0" in
    */*) script_path="$0" ;;
    *) script_path="$(command -v "$0")" ;;
esac
case "$script_path" in
    /*) script_dir="${script_path%/*}"; [ -n "$script_dir" ] || script_dir="/" ;;
    */*) script_dir="${script_path%/*}" ;;
    *) script_dir="." ;;
esac
bin_dir="$(CDPATH= cd -P "$script_dir" && pwd -P)"

find_argument_value() {
    argument_name="$1"
    shift

    while [ "$#" -gt 0 ]; do
        if [ "$1" = "$argument_name" ]; then
            shift
            if [ "$#" -gt 0 ]; then
                argument_value="$1"
                return 0
            fi
            return 1
        fi
        shift
    done

    return 1
}

relocatable=
for argument do
    if [ "$argument" = "-r" ]; then
        relocatable=1
    fi
done

if [ -n "$relocatable" ]; then
    # Xcode's Ld job names the objects with -filelist and asks for a
    # -dependency_info file; SwiftPM's driver names them on the command
    # line. Real lld has no -r, so merge the objects into a static
    # archive, which the librarian downstream flattens back into objects.
    if ! find_argument_value -o "$@"; then
        echo "ld64.lld trampoline: -r needs an output." >&2
        echo "Please file an issue at https://github.com/AliEmreSenel/xtool-rs/issues" >&2
        echo "  Arguments: $@" >&2
        exit 2
    fi
    output="$argument_value"

    if find_argument_value -filelist "$@"; then
        filelist="$argument_value"
    else
        # The objects are the arguments that name files. Drop the flags
        # a link takes, and the values that belong to them.
        filelist="$output.merge.list"
        : > "$filelist"
        values=0
        for argument do
            if [ "$values" -gt 0 ]; then
                values=$((values - 1))
                continue
            fi
            case "$argument" in
                -platform_version) values=3 ;;
                -arch|-arch_only|-syslibroot|-isysroot|-o|-L|-l|-F|-framework)
                    values=1 ;;
                -iframework|-rpath|-install_name|-dependency_info|-filelist)
                    values=1 ;;
                -sdk_version|-object_path_lto|-e|-m|-Xlinker) values=1 ;;
                -*) ;;
                *) printf '%s\n' "$argument" >> "$filelist" ;;
            esac
        done
    fi

    if find_argument_value -dependency_info "$@"; then
        dependency_info="$argument_value"
    else
        dependency_info="$output.dependency_info"
    fi

    exec "$bin_dir/llvm-lib" -static \
        -filelist "$filelist" \
        -dependency_info "$dependency_info" \
        -o "$output"
fi

# Say "link for this OS" lld's way. The legacy option is clang's, and lld
# rejects a link that has no -platform_version at all.
platform=
min_version=
legacy_flag=
sysroot=
driver_wrote_platform_version=
expecting=
for argument do
    if [ -n "$expecting" ]; then
        if [ "$expecting" = sysroot ]; then
            sysroot="$argument"
        else
            platform="$expecting"
            min_version="$argument"
            legacy_flag=$argument_was_flag
        fi
        expecting=
        continue
    fi
    case "$argument" in
        -platform_version) driver_wrote_platform_version=1;;
        -iphoneos_version_min|-ios_version_min) expecting=ios; argument_was_flag=$argument;;
        -macosx_version_min|-macos_version_min) expecting=macos; argument_was_flag=$argument;;
        -appletvos_version_min|-tvos_version_min) expecting=tvos; argument_was_flag=$argument;;
        -watchos_version_min) expecting=watchos; argument_was_flag=$argument;;
        -bridgeos_version_min) expecting=bridgeos; argument_was_flag=$argument;;
        -syslibroot) expecting=sysroot;;
    esac
done

if [ -z "$driver_wrote_platform_version" ] && [ -n "$platform" ] &&
    [ -n "$min_version" ]; then
    # The third field is the SDK version, recorded in LC_BUILD_VERSION.
    sdk_version=
    if [ -f "$sysroot/SDKSettings.json" ]; then
        sdk_version=$(sed -n \
            's/.*"Version"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' \
            "$sysroot/SDKSettings.json" | head -n 1)
    fi
    [ -n "$sdk_version" ] || sdk_version=$min_version

    # Drop the legacy pair, which lld's parser does not know.
    dropping=
    for argument do
        if [ -n "$dropping" ]; then
            dropping=
            shift
            continue
        fi
        if [ "$argument" = "$legacy_flag" ]; then
            dropping=1
            shift
            continue
        fi
        set -- "$@" "$argument"
        shift
    done

    set -- "$@" -platform_version "$platform" "$min_version" "$sdk_version"
fi

exec "$bin_dir/orig/ld64.lld" "$@"
"#;

/// `bin/llvm-lib`, the librarian.
///
/// Xcode's Libtool job names a target's objects with `-filelist`, xtool's own
/// archive step names them on the command line, and SwiftPM's driver names
/// them with `-out:` and its own list: the file accepts all of them and
/// writes the archive with the toolchain's `llvm-ar`. A target that compiles
/// no sources - the wrapper product of a binary target - names none. Real
/// libtool answers an empty list with an empty archive: the product has no
/// objects of its own, and the code it stands for reaches the link that
/// imports it from the archives its own flags name. This file writes the same
/// empty archive, and merges nothing: a member borrowed from a library the
/// job did not name would put code into a product its build never compiled.
const LLVM_LIB_SHIM: &str = r#"#!/bin/sh
# llvm-lib: the librarian.

set -uef

case "$0" in
    */*) script_path="$0" ;;
    *) script_path="$(command -v "$0")" ;;
esac
case "$script_path" in
    /*) script_dir="${script_path%/*}"; [ -n "$script_dir" ] || script_dir="/" ;;
    */*) script_dir="${script_path%/*}" ;;
    *) script_dir="." ;;
esac
bin_dir="$(CDPATH= cd -P "$script_dir" && pwd -P)"

output=
filelist=
dependency_info=
inputs=
expecting=
skip=0
add_input() {
    inputs="$inputs$1
"
}
for argument do
    if [ -n "$expecting" ]; then
        case "$expecting" in
            output) output=$argument ;;
            filelist) filelist=$argument ;;
            dependency_info) dependency_info=$argument ;;
        esac
        expecting=
        continue
    fi
    if [ "$skip" -gt 0 ]; then
        skip=$((skip - 1))
        continue
    fi
    case "$argument" in
        -o) expecting=output ;;
        -filelist) expecting=filelist ;;
        -dependency_info) expecting=dependency_info ;;
        -out:?*|/OUT:?*|/out:?*) output=${argument#*:} ;;
        -platform_version) skip=3 ;;
        -arch|-arch_only|-syslibroot|-isysroot|-L|-l|-F|-framework|-iframework|-rpath)
            skip=1 ;;
        -install_name|-object_path_lto|-e|-m|-Xlinker|-compatibility_version)
            skip=1 ;;
        -current_version|-sdk_version|-machine|-def|-subsystem|-ignore) skip=1 ;;
        -*) ;;
        *) add_input "$argument" ;;
    esac
done

if [ -z "$output" ]; then
    echo "llvm-lib: no output archive named." >&2
    exit 2
fi

# The objects the job names: the file list first, then the command line.
if [ -n "$filelist" ] && [ -s "$filelist" ]; then
    while IFS= read -r line; do
        [ -n "$line" ] && add_input "$line"
    done < "$filelist"
fi

if [ -z "$inputs" ]; then
    # The job names no objects, and real libtool answers with an empty
    # archive. Nothing is merged in from a library the job did not name.
    printf '!<arch>\n' > "$output"
    # The driver reads the dependency file as ld64 records: an opcode byte
    # opens each, a NUL ends its name. The file opens with a version
    # record, opcode 0x00, and this archive carries no input to name. A
    # file that opens any other way the driver calls corrupt.
    if [ -n "$dependency_info" ]; then
        printf '\000libtool\000' > "$dependency_info"
    fi
    exit 0
fi

# The archive: the objects, in the order named, with the symbol table.
set --
old_ifs=$IFS
IFS='
'
for input in $inputs; do
    set -- "$@" "$input"
done
IFS=$old_ifs
"$bin_dir/llvm-ar" crs "$output" "$@"

# The dependency file, for a job that asks: the version record, then one
# input record per object - opcode, flags, name, NUL.
if [ -n "$dependency_info" ]; then
    printf '\000libtool\000' > "$dependency_info"
    for input in "$@"; do
        printf '\001\001%s\000' "$input" >> "$dependency_info"
    done
fi
"#;

/// `bin/swift-autolink-extract`.
///
/// SwiftBuild plans a swift-autolink-extract task for the SDK it synthesises
/// for a `--swift-sdk` build: the synthesised SDK's target properties name no
/// build version platform, so the image format it infers is ELF and the task
/// is planned even for Mach-O objects. The host's tool reads ELF objects
/// only, stopping at a Mach-O one with "Don't know how to extract from object
/// fileformat", so the bundle carries this reader. It writes a 64-bit
/// little-endian Mach-O's linker options - the `LC_LINKER_OPTION` strings
/// ld64 honours, and the entries of `__swift1_autolink_entries` and
/// `__swift1_autolink`, which the section stores NUL-separated - one per
/// line. An object that is not that image, or carries neither, contributes
/// nothing.
const SWIFT_AUTOLINK_EXTRACT: &str = r#"#!/bin/sh
# swift-autolink-extract: read the __swift1_autolink sections of each object
# and write the linker flags they carry, one per line.

set -eu
LC_ALL=C
export LC_ALL

out=
inputs=
while [ "$#" -gt 0 ]; do
    case "$1" in
        -o)
            if [ "$#" -lt 2 ]; then
                echo "swift-autolink-extract: -o names no file." >&2
                exit 2
            fi
            out=$2
            shift 2
            ;;
        *)
            inputs="$inputs$1
"
            shift
            ;;
    esac
done
if [ -z "$out" ]; then
    echo "swift-autolink-extract: no -o output named." >&2
    exit 2
fi

: > "$out"
old_ifs=$IFS
IFS='
'
for input in $inputs; do
    [ -f "$input" ] || continue
    od -An -tu1 -v "$input" | awk '
        function le32(p) { return b[p] + b[p + 1] * 256 + b[p + 2] * 65536 + b[p + 3] * 16777216 }
        function le64(p) { return le32(p) + le32(p + 4) * 4294967296 }
        function be32(p) { return b[p] * 16777216 + b[p + 1] * 65536 + b[p + 2] * 256 + b[p + 3] }
        function section_name(sp,  i, s) {
            s = ""
            for (i = 0; i < 16; i++) {
                if (b[sp + i] == 0) break
                s = s chr[b[sp + i]]
            }
            return s
        }
        { for (i = 1; i <= NF; i++) b[n++] = $i + 0 }
        END {
            for (i = 0; i < 256; i++) chr[i] = sprintf("%c", i)
            base = -1
            if (b[0] == 202 && b[1] == 254 && b[2] == 186 && b[3] == 190)
                base = be32(24)
            else if (b[0] == 202 && b[1] == 254 && b[2] == 186 && b[3] == 191)
                base = be32(20)
            else if (b[0] == 207 && b[1] == 250 && b[2] == 237 && b[3] == 254)
                base = 0
            if (base < 0) exit
            p = base + 32
            for (c = 0; c < le32(base + 12); c++) {
                cmd = le32(p)
                cmdsize = le32(p + 4)
                if (cmdsize < 8) break
                if (cmd == 25) {
                    sp = p + 72
                    for (s = 0; s < le32(p + 64); s++) {
                        nm = section_name(sp)
                        if (nm == "__swift1_autolink_entries" || nm == "__swift1_autolink") {
                            line = ""
                            for (i = 0; i < le64(sp + 40); i++) {
                                if (b[le32(sp + 48) + i] == 0) {
                                    if (line != "") print line
                                    line = ""
                                } else {
                                    line = line chr[b[le32(sp + 48) + i]]
                                }
                            }
                            if (line != "") print line
                        }
                        sp += 80
                    }
                } else if (cmd == 5) {
                    count = le32(p + 8)
                    sp = p + 12
                    limit = p + cmdsize
                    for (s = 0; s < count && sp < limit; s++) {
                        line = ""
                        while (sp < limit && b[sp] != 0) {
                            line = line chr[b[sp]]
                            sp++
                        }
                        if (line != "") print line
                        sp++
                    }
                }
                p += cmdsize
            }
        }
    ' >> "$out"
done
IFS=$old_ifs
"#;

/// Link `from` at `to`, keeping whatever `to` already is.
fn link_into(from: &Path, to: &Path) -> Result<()> {
    if to.symlink_metadata().is_ok() {
        return Ok(());
    }
    std::os::unix::fs::symlink(from, to)?;
    Ok(())
}

/// The platform manifests get these so that Swift's build system finds the
/// toolchain resources, links with `lld`, and skips its own codesign step.
fn patch_platform_manifest(path: &Path) -> Result<()> {
    let mut value = plistx::decode(&std::fs::read(path)?)?;
    let mut defaults = value
        .as_dictionary()
        .and_then(|d| d.get("DefaultProperties"))
        .and_then(|v| v.as_dictionary())
        .cloned()
        .unwrap_or_default();
    defaults.insert(
        "SWIFT_RESOURCE_DIR".into(),
        plist::Value::from(
            "$(PLATFORM_DIR)/../../Toolchains/XcodeDefault.xctoolchain/usr/lib/swift",
        ),
    );
    defaults.insert(
        "CLANG_RESOURCE_DIR".into(),
        plist::Value::from("$(SWIFT_RESOURCE_DIR)/clang"),
    );
    defaults.insert("ALTERNATE_LINKER".into(), plist::Value::from("lld"));
    // Stub out codesign as /bin/true: SwiftBuild emits CodeSign tasks (for
    // example when building for the simulator) and xtool signs after building.
    defaults.insert("CODESIGN".into(), plist::Value::from("true"));

    let dict = value
        .as_dictionary_mut()
        .ok_or_else(|| Error::msg(format!("Could not read '{}'", path.display())))?;
    dict.insert(
        "DefaultProperties".into(),
        plist::Value::Dictionary(defaults),
    );

    // A non-atomic write would rewrite the inode a normal SDK hard-links into
    // the Xcode copy it owns.
    crate::paths::write_atomic(path, &plistx::encode_xml(&value)?)
}

/// SwiftPM reads `CanonicalName` out of an SDK's settings, drops the version
/// off the end and names the destination platform by what is left. Apple
/// spells it `iphoneos` and `macosx`, SwiftPM knows `ios` and `macos`, and a
/// name it does not know ends a `swift build --swift-sdk` before it starts:
/// "unable to find platform for 'iphoneos'". The settings inside a bundle are
/// xtool's own, so they carry the names the tool understands, and
/// `DefaultTargetName` names the triple an SDK query that asks for none gets.
/// An Apple SDK is read from its plist, which is given the same names as its
/// JSON, file for file.
fn patch_sdk_settings(platform_dir: &Path, triple: &str) -> Result<()> {
    let sdks = platform_dir.join("Developer/SDKs");
    for sdk in std::fs::read_dir(&sdks).into_iter().flatten().flatten() {
        // A base SDK directory is a link: reading and writing go through to
        // the one settings file the platform has.
        let json = sdk.path().join("SDKSettings.json");
        if let Ok(text) = std::fs::read_to_string(&json) {
            if let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&text) {
                if let Some(dict) = value.as_object_mut() {
                    rename_sdk_platform(dict, triple);
                    crate::paths::write_atomic(&json, serde_json::to_string(&value)?.as_bytes())?;
                }
            }
        }
        let plist = sdk.path().join("SDKSettings.plist");
        if let Ok(data) = std::fs::read(&plist) {
            let mut value = plistx::decode(&data)?;
            if let Some(dict) = value.as_dictionary_mut() {
                rename_sdk_platform_plist(dict, triple);
                crate::paths::write_atomic(&plist, &plistx::encode_binary(&value)?)?;
            }
        }
    }
    Ok(())
}

/// Take out the SDK's module of compiler-replaced C headers.
///
/// The Darwin foundation module maps declare `float.h`, `iso646.h` and
/// `stddef.h` a second time in a module gated on a feature the integrated
/// driver sets after checking the search paths - the module exists only to
/// shout early about a misconfigured search path. swift-frontend is given no
/// such feature, so the gate blocks it and takes `Darwin` down with it; open
/// the gate and clang builds the module into a cycle. The bundle's search
/// paths are the bundle's own, so the shout is moot and the module goes:
/// clang then reads those headers as the foundation modules already list
/// them.
fn strip_obsolete_header_module(sdk: &Path) -> Result<()> {
    for name in [
        "DarwinFoundation1.modulemap",
        "DarwinFoundation2.modulemap",
        "DarwinFoundation3.modulemap",
    ] {
        let path = sdk.join("usr/include").join(name);
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let mut kept = String::with_capacity(text.len());
        let mut inside = false;
        let mut depth = 0usize;
        for line in text.lines() {
            if !inside && line.contains("module _c_standard_library_obsolete") {
                inside = true;
                depth = 0;
            }
            if inside {
                depth += line.matches('{').count();
                let closes = line.matches('}').count();
                if closes >= depth {
                    inside = false;
                } else {
                    depth -= closes;
                }
                continue;
            }
            kept.push_str(line);
            kept.push('\n');
        }
        if kept != text {
            crate::paths::write_atomic(&path, kept.as_bytes())?;
        }
    }
    Ok(())
}

/// Teach the SDK's C headers the `__intN_t` keywords: the shim goes into
/// `usr/include`, and every header that uses one of the keywords as a word
/// gets an include of it. Swift compiles the clang modules out of the SDK's
/// headers as written, and on this clang the keywords are unknown identifiers,
/// so the typedefs must be visible inside each module's own compilation - a
/// force-include on the main unit never reaches a module build.
fn patch_intn_keywords(sdk: &Path) -> Result<()> {
    let include = sdk.join("usr/include");
    crate::paths::write_atomic(
        &include.join("xtool-intn-compat.h"),
        CLANG_COMPAT_HEADER.as_bytes(),
    )?;
    let mut headers = Vec::new();
    collect_headers(&include, &mut headers);
    for path in headers {
        // The shim itself typedefs the keywords; it must not include itself.
        if path
            .file_name()
            .is_some_and(|name| name == "xtool-intn-compat.h")
        {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        if !uses_intn_keyword(&text) {
            continue;
        }
        crate::paths::write_atomic(
            &path,
            format!("#include <xtool-intn-compat.h>\n{text}").as_bytes(),
        )?;
    }
    Ok(())
}

/// Every header below `dir`, following the links a generated SDK's tree is
/// made of.
fn collect_headers(dir: &Path, headers: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_headers(&path, headers);
        } else if path.extension().is_some_and(|name| name == "h") {
            headers.push(path);
        }
    }
}

/// Whether the text uses an Apple-clang `__intN_t` keyword as a word.
fn uses_intn_keyword(text: &str) -> bool {
    [
        "__int8_t",
        "__int16_t",
        "__int32_t",
        "__int64_t",
        "__uint8_t",
        "__uint16_t",
        "__uint32_t",
        "__uint64_t",
    ]
    .iter()
    .any(|keyword| {
        text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .any(|word| word == *keyword)
    })
}

/// Record this toolchain's version in the platform's test-module interfaces.
///
/// XCTest and Testing are *package* modules (`-package-name`), and Swift
/// accepts a package interface only from the exact compiler that built it -
/// the bundle ships Apple's, which records Apple's build, and the compiler
/// refuses it: "this SDK is not supported by the compiler". Ordinary modules
/// load across patch releases, so only these two interfaces are rewritten.
fn patch_interface_versions(platform_dir: &Path) -> Result<()> {
    let mut targets = Vec::new();
    for module in ["XCTest", "Testing"] {
        let dir = platform_dir.join(format!("Developer/usr/lib/{module}.swiftmodule"));
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path
                .extension()
                .is_some_and(|name| name == "swiftinterface")
            {
                targets.push(path);
            }
        }
    }
    if targets.is_empty() {
        return Ok(());
    }
    let swiftc = crate::toolchain::swift_binary()?;
    let output = Command::new(&swiftc).arg("--version").output()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let Some(version) = stdout.lines().next() else {
        return Ok(());
    };
    let version = version.trim_end();
    for path in targets {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let kept: String = text
            .lines()
            .map(|line| {
                if line.starts_with("// swift-compiler-version:") {
                    format!("// swift-compiler-version: {version}\n")
                } else {
                    format!("{line}\n")
                }
            })
            .collect();
        if kept != text {
            crate::paths::write_atomic(&path, kept.as_bytes())?;
        }
    }
    Ok(())
}

/// The canonical name SwiftPM's reader knows: `iphoneos27.1` becomes
/// `ios27.1` and `macosx27.0` becomes `macos27.0`. A simulator keeps Apple's
/// spelling, which Swift already knows as its own platform's name: renaming
/// it to the device's name makes the device and simulator SDKs claim one
/// canonical name, and the SDK registry refuses the second one - "SDK
/// 'ios27.1' already registered".
fn swift_canonical_name(canonical: &str) -> Option<String> {
    let prefix: String = canonical
        .chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .collect();
    let name = match prefix.as_str() {
        "iphoneos" => "ios",
        "macosx" => "macos",
        _ => return None,
    };
    let suffix = canonical.trim_start_matches(|c: char| c.is_ascii_alphabetic());
    Some(format!("{name}{suffix}"))
}

/// One SDK's JSON settings: the name SwiftPM can read, and the triple a query
/// that names none gets.
fn rename_sdk_platform(dict: &mut serde_json::Map<String, serde_json::Value>, triple: &str) {
    let canonical = dict
        .get("CanonicalName")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_owned();
    if let Some(name) = swift_canonical_name(&canonical) {
        dict.insert("CanonicalName".to_owned(), serde_json::Value::String(name));
    }
    dict.insert(
        "DefaultTargetName".to_owned(),
        serde_json::Value::String(triple.to_owned()),
    );
}

/// The same, in a plist.
fn rename_sdk_platform_plist(dict: &mut plist::Dictionary, triple: &str) {
    let canonical = dict
        .get("CanonicalName")
        .and_then(|v| v.as_string())
        .unwrap_or_default()
        .to_owned();
    if let Some(name) = swift_canonical_name(&canonical) {
        dict.insert("CanonicalName".into(), plist::Value::from(name));
    }
    dict.insert("DefaultTargetName".into(), plist::Value::from(triple));
}

/// What the builder is fed from, so it can be aimed at chosen tools and needs
/// nothing from the network.
#[derive(Debug, Default, Clone)]
pub struct Overrides {
    /// The Mach-O linker, in place of the one the machine's tools offer.
    pub lld: Option<PathBuf>,
    /// The toolchain's clang builtin headers. A test injects a stand-in, so a
    /// build needs no Swift toolchain.
    pub clang_headers: Option<PathBuf>,
}

impl Overrides {
    /// `XTOOL_LLD_MACHO` and `XTL_CLANG_HEADERS_DIR`.
    pub fn from_env() -> Overrides {
        Overrides {
            lld: std::env::var_os("XTOOL_LLD_MACHO").map(PathBuf::from),
            clang_headers: std::env::var_os("XTL_CLANG_HEADERS_DIR").map(PathBuf::from),
        }
    }
}

/// Assembles a Darwin SDK bundle: the LLVM toolset, assembled from the
/// machine's own tools, a filtered copy of Xcode's developer directory, and
/// the metadata that ties them together.
pub struct Builder {
    pub input: Input,
    pub output: PathBuf,
    pub mode: Mode,
    /// Injected, not read from the environment inside the builder: a build is
    /// then reproducible, and tests do not share one process environment.
    pub overrides: Overrides,
}

impl Builder {
    pub async fn build(&self) -> Result<()> {
        let sdk_version = current_sdk_version();

        let _ = std::fs::remove_dir_all(&self.output);
        std::fs::create_dir_all(&self.output)?;

        self.install_toolset(&self.output).await?;
        let dev = self.install_developer(&self.output)?;
        // The installer dropped the toolchain's clang builtin headers; the
        // importer needs them inside the bundle, and `import Darwin` fails at
        // the first `<stdarg.h>` without them.
        add_host_clang_resource_dir(&self.output, self.overrides.clang_headers.as_deref())?;

        let iphone_os = sdk_name(&dev, "iPhoneOS", "iPhoneOS")?;
        let iphone_sim = sdk_name(&dev, "iPhoneSimulator", "iPhoneSimulator")?;
        let mac_os = sdk_name(&dev, "MacOSX", "MacOSX")?;
        println!("- {iphone_os}\n- {iphone_sim}\n- {mac_os}");

        println!("[Writing metadata]");
        std::fs::write(self.output.join("info.json"), INFO_JSON)?;
        std::fs::write(self.output.join("toolset.json"), toolset_json())?;
        std::fs::write(self.output.join("toolset-swb.json"), toolset_swb_json())?;

        let triple = |platform: &str, sdk: &str| Triple {
            sdk_root_path: format!("Developer/Platforms/{platform}.platform/Developer/SDKs/{sdk}"),
            include_search_paths: vec![format!(
                "Developer/Platforms/{platform}.platform/Developer/usr/lib"
            )],
            // The SDK's own Swift libraries. The driver builds its search
            // paths from the toolset's install directory, which on Linux is a
            // host directory, and never adds the SDK's `usr/lib/swift`: the
            // `.tbd` files there carry the full runtime ABI, the C entry
            // points (`swift_once` and friends) that ObjC++ code and the
            // toolchain's compatibility libraries reference. The SDK's
            // directory leads: a `-lswiftCore` resolves to the first match,
            // and the toolchain's own, older copies of those `.tbd` files
            // list only today's ABI, leaving the compatibility entry points
            // undefined.
            library_search_paths: vec![
                format!(
                    "Developer/Platforms/{platform}.platform/Developer/SDKs/{sdk}/usr/lib/swift"
                ),
                format!("Developer/Platforms/{platform}.platform/Developer/usr/lib"),
            ],
            swift_resources_path: "Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift"
                .to_owned(),
            swift_static_resources_path:
                "Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift_static".to_owned(),
            toolset_paths: vec!["toolset.json".to_owned()],
        };
        let definition = SdkDefinition {
            schema_version: "4.0".to_owned(),
            target_triples: BTreeMap::from([
                ("arm64-apple-ios".to_owned(), triple("iPhoneOS", &iphone_os)),
                (
                    "arm64-apple-ios-simulator".to_owned(),
                    triple("iPhoneSimulator", &iphone_sim),
                ),
                (
                    "x86_64-apple-ios-simulator".to_owned(),
                    triple("iPhoneSimulator", &iphone_sim),
                ),
                ("arm64-apple-macosx".to_owned(), triple("MacOSX", &mac_os)),
                ("x86_64-apple-macosx".to_owned(), triple("MacOSX", &mac_os)),
            ]),
        };
        std::fs::write(
            self.output.join("swift-sdk.json"),
            serde_json::to_vec(&definition).expect("SDK definition is serialisable"),
        )?;
        std::fs::write(
            self.output.join("darwin-sdk-version.txt"),
            format!("{sdk_version}\n"),
        )?;
        Ok(())
    }

    /// The toolset: the machine's own tools, arranged the way Swift's build
    /// systems expect them. Nothing is downloaded.
    ///
    /// A compiler driver runs the tools beside itself, so the toolset's `bin`
    /// carries the Swift toolchain's binaries as links: a driver run as this
    /// `swiftc` finds its `swift-frontend`. Three files of xtool's own stand
    /// in that bin - the linker trampoline, the librarian, and the Mach-O
    /// reader `swift-autolink-extract` - and the link loop keeps out of their
    /// names.
    async fn install_toolset(&self, output: &Path) -> Result<()> {
        let toolset = output.join("toolset");
        let bin = toolset.join("bin");
        std::fs::create_dir_all(bin.join("orig"))?;

        // Swift's swift-build backend expects an Apple-flavoured librarian for
        // Apple platforms; it accepts `llvm-lib` when it is named explicitly.
        // The toolchain ships neither librarian, so the bin carries one that
        // writes the archive with the toolchain's `llvm-ar`. `libtool` names
        // the same file, for a job that runs that one.
        let llvm_lib = bin.join("llvm-lib");
        std::fs::write(&llvm_lib, LLVM_LIB_SHIM)?;
        set_mode(&llvm_lib, 0o755)?;
        std::os::unix::fs::symlink("llvm-lib", bin.join("libtool"))?;

        // `lld` has no `-r`, which SwiftBuild uses to merge a module's
        // per-file objects, and clang's driver passes ld64 flags lld does not
        // know: the trampoline answers both. It execs the linker behind it
        // from `bin/orig`, which is the machine's Mach-O-capable `lld` - the
        // one beside a Swift toolchain is built for ELF and refuses an Apple
        // link.
        let ld64 = bin.join("ld64.lld");
        std::fs::write(&ld64, LD64_TRAMPOLINE)?;
        set_mode(&ld64, 0o755)?;
        let linker = macho_linker(&self.overrides, &toolset.join("probe"))?;
        std::os::unix::fs::symlink(&linker, bin.join("orig/ld64.lld"))?;

        // SwiftBuild plans a swift-autolink-extract task for the SDK it
        // synthesises for a `--swift-sdk` build, and the host's tool reads
        // ELF objects only: it stops on a Mach-O one. This file reads the
        // Mach-O autolink section, and the toolset's bin is where the
        // driver looks for it.
        let autolink = bin.join("swift-autolink-extract");
        std::fs::write(&autolink, SWIFT_AUTOLINK_EXTRACT)?;
        set_mode(&autolink, 0o755)?;

        // A compiler driver runs the tools beside itself, and the toolset
        // names this bin's `swiftc`: the Swift toolchain's binaries are
        // linked in beside it, so a driver run as this `swiftc` finds its
        // `swift-frontend`. The bundle's own files stand where they are on
        // purpose - the linker, the librarian, the autolink reader above -
        // and the links keep out of their names.
        let swift = crate::toolchain::swift_binary()?;
        let swiftc = crate::toolchain::driver(&swift, "swiftc")?;
        for entry in std::fs::read_dir(swiftc.parent().unwrap_or(Path::new("")))?.flatten() {
            link_into(&entry.path(), &bin.join(entry.file_name()))?;
        }

        // SwiftBuild's Swift jobs name the toolchain's plugin paths under the
        // toolset: `-plugin-path toolset/lib/swift/host/plugins`, and the
        // in-process plugin server beside it. The toolset is LLVM's and owns
        // no Swift files, so the toolchain whose binaries link in above
        // answers the names: the macros its compiler carries - Observation
        // and friends - load from there.
        let swift_host = swiftc
            .parent()
            .and_then(Path::parent)
            .map(|prefix| prefix.join("lib/swift/host"))
            .filter(|host| host.is_dir())
            .ok_or_else(|| Error::msg("the Swift toolchain has no lib/swift/host"))?;
        symlink(
            &toolset.join("lib/swift/host"),
            swift_host
                .to_str()
                .ok_or_else(|| Error::msg("toolchain path is not UTF-8"))?,
        )?;
        Ok(())
    }

    /// The filtered `Contents/Developer` tree, as `output/Developer`.
    fn install_developer(&self, output: &Path) -> Result<PathBuf> {
        let dev = output.join("Developer");
        let app_dir: PathBuf;
        // The unpacked archive, once it has served its purpose.
        let mut stage: Option<PathBuf> = None;
        // How many members the SDK wants, for progress while walking the tree.
        let mut wanted: Option<usize> = None;

        match (&self.input, self.mode) {
            (Input::Xip(path), Mode::BuildSlim) => {
                // A slim bundle keeps no Xcode: only the files it wants, and
                // the developer images, are read out of the archive, into a
                // staging folder inside the bundle they then move from.
                let dir = output.join("DeveloperStage");
                std::fs::create_dir(&dir)?;
                let names = crate::xip::extract_matching(
                    path,
                    &dir,
                    &|name| is_wanted(name) || crate::ddistore::is_member(name),
                    |done, total| {
                        if let Some(percent) =
                            done.checked_mul(100).and_then(|n| n.checked_div(total))
                        {
                            print!("\r[Extracting XIP] {percent}%");
                        }
                    },
                )?;
                println!();
                wanted = Some(names.iter().filter(|n| is_wanted(n)).count());
                let mut apps = std::fs::read_dir(&dir)?
                    .filter_map(|e| e.ok())
                    .map(|e| e.path())
                    .filter(|p| p.extension().is_some_and(|x| x == "app"))
                    .collect::<Vec<_>>();
                app_dir = match apps.len() {
                    1 => apps.remove(0),
                    0 => {
                        return Err(Error::msg("Unrecognized xip layout (Xcode.app not found)"));
                    }
                    _ => {
                        return Err(Error::msg("Unrecognized xip layout (multiple apps found)"));
                    }
                };
                stage = Some(dir);
            }
            (Input::Xip(path), Mode::BuildNormal) => {
                // A normal bundle keeps the app, so unpack it in place and trim.
                let names = extract_xip(path, output)?;
                wanted = Some(names.iter().filter(|n| is_wanted(n)).count());
                app_dir = output.join("Xcode.app");
                clean_up_xcode(&app_dir)?;
            }
            (Input::Xip(_), Mode::Update) => {
                return Err(Error::msg("Can't update with xip input"));
            }
            (Input::Dmg(_), _) => {
                return Err(Error::msg(
                    "an Xcode disk image carries no Swift toolchain a bundle can build with; \
                     install from a current Xcode, then add this one's SDKs with `xtool sdk import`",
                ));
            }
            (Input::App(app), Mode::BuildSlim) => app_dir = app.clone(),
            (Input::App(app), Mode::Update) => {
                app_dir = app.clone();
                // We own this copy, so drop what the SDK bundle does not need.
                clean_up_xcode(&app_dir)?;
            }
            (Input::App(app), Mode::BuildNormal) => {
                let expected = output.join("Xcode.app/Contents");
                std::fs::create_dir_all(&expected)?;
                println!("[Copying Xcode.app] This might take a minute...");
                for child in EXPECTED_XCODE_CHILDREN {
                    let source = app.join("Contents").join(child);
                    if !source.exists() {
                        return Err(Error::msg(format!(
                            "The provided directory at '{}' does not appear to be a known version of Xcode: could not read '{}'",
                            app.display(),
                            source.display()
                        )));
                    }
                    copy_item(&source, &expected.join(child))?;
                }
                app_dir = output.join("Xcode.app");
            }
        }

        // The developer images the same Xcode carries go to xtool's store,
        // so a device can be mounted without the Xcode again.
        match crate::ddistore::harvest_app(&app_dir) {
            Ok(found) if !found.is_empty() => {
                println!("[Developer images] {}", found.describe());
            }
            Ok(_) => {}
            Err(e) => println!("[Developer images] not stored: {e}"),
        }

        std::fs::create_dir(&dev)?;
        let mut to_do = vec!["Contents/Developer".to_string()];
        let mut count = 0usize;
        while let Some(next) = to_do.pop() {
            // Listed first: a staged entry moves out of the folder it is read from.
            let children =
                std::fs::read_dir(app_dir.join(&next))?.collect::<std::io::Result<Vec<_>>>()?;
            for child in children {
                let path = format!("{next}/{}", child.file_name().to_string_lossy());
                if !is_wanted(&path) {
                    continue;
                }
                count += 1;
                match wanted {
                    Some(total) => {
                        // An archive with nothing wanted has no percentage to show.
                        if let Some(percent) =
                            count.checked_mul(100).and_then(|n| n.checked_div(total))
                        {
                            print!("\r[Installing SDKs] {percent}%");
                        }
                    }
                    None if count.is_multiple_of(100) => {
                        print!("\r[Installing SDKs] Installed {count} files");
                    }
                    _ => {}
                }

                let Some(inside) = path.strip_prefix("Contents/Developer/") else {
                    continue;
                };
                if inside.is_empty() {
                    continue;
                }
                let dest = dev.join(inside);
                // Links are copied as links, never walked: Xcode's trees chain
                // into themselves (MacOSX's Ruby.framework has a `ruby` link
                // naming its own directory), so a walk that follows them copies
                // every SDK twice and ends where link resolution runs out.
                let kind = child.file_type()?;
                if kind.is_dir() {
                    to_do.push(path);
                    std::fs::create_dir(&dest)?;
                } else if self.mode.uses_hard_links() {
                    // The bundle keeps Xcode.app, so don't store these files twice.
                    // `link(2)` on a symlink links the link, as Foundation's
                    // `linkItem` does, so the tree's layout is kept.
                    std::fs::hard_link(child.path(), &dest)?;
                } else if stage.is_some() {
                    // The staged files are the bundle's own: they move, so
                    // the disk holds one copy of the SDK, not two.
                    std::fs::rename(child.path(), &dest)?;
                } else if kind.is_symlink() {
                    std::os::unix::fs::symlink(std::fs::read_link(child.path())?, &dest)?;
                } else {
                    // A slim bundle has no Xcode.app, so its copies stand alone.
                    std::fs::copy(child.path(), &dest)?;
                }
            }
        }
        if wanted.is_some() {
            // Otherwise the last line can read 99%.
            print!("\r[Installing SDKs] 100%");
        }
        println!();

        if let Some(stage) = stage {
            println!("[Cleaning up]");
            std::fs::remove_dir_all(&stage)?;
        }

        println!("[Finalizing SDKs]");
        for (platform, triple) in [
            ("iPhoneOS", "arm64-apple-ios"),
            ("MacOSX", "arm64-apple-macosx"),
            ("iPhoneSimulator", "arm64-apple-ios-simulator"),
        ] {
            let platform_dir = dev.join(format!("Platforms/{platform}.platform"));
            patch_platform_manifest(&platform_dir.join("Info.plist"))?;
            patch_sdk_settings(&platform_dir, triple)?;
            let sdk_dir = platform_dir.join(format!("Developer/SDKs/{platform}.sdk"));
            strip_obsolete_header_module(&sdk_dir)?;
            patch_intn_keywords(&sdk_dir)?;
            patch_interface_versions(&platform_dir)?;

            // XCTest and Testing live in the *.platform directory rather than in
            // the SDK, and Xcode adds those paths only when building tests.
            // SwiftPM has no framework search paths outside macOS, so the
            // frameworks are symlinked into the SDK and the platform's `usr/lib`
            // is listed as an include/library path in `swift-sdk.json`.
            let lib = "../../../../../Library";
            let frameworks = platform_dir.join(format!(
                "Developer/SDKs/{platform}.sdk/System/Library/Frameworks"
            ));
            for (name, target) in [
                (
                    "Testing.framework",
                    format!("{lib}/Frameworks/Testing.framework"),
                ),
                (
                    "XCTest.framework",
                    format!("{lib}/Frameworks/XCTest.framework"),
                ),
                (
                    "XCUIAutomation.framework",
                    format!("{lib}/Frameworks/XCUIAutomation.framework"),
                ),
                (
                    "XCTestCore.framework",
                    format!("{lib}/PrivateFrameworks/XCTestCore.framework"),
                ),
            ] {
                symlink(&frameworks.join(name), &target)?;
            }

            // swiftc's plugin server and its macro plugins: xtool's own.
            // Xcode's copies are macOS binaries, so the copied directory goes
            // whole; the macros the user's compiler carries - Observation
            // and friends - load from the toolchain's plugin directory.
            let plugins = platform_dir.join("Developer/usr/lib/swift/host/plugins");
            if std::fs::symlink_metadata(&plugins).is_ok_and(|m| m.is_dir()) {
                std::fs::remove_dir_all(&plugins)?;
            }
            arm_macro_server(&platform_dir, &std::env::current_exe()?)?;
        }

        // The intrinsics in here depend on the host's LLVM version, so the
        // installer replaces them with the host's own clang resource directory.
        let _ = std::fs::remove_dir_all(
            dev.join("Toolchains/XcodeDefault.xctoolchain/usr/lib/swift/clang/include"),
        );

        Ok(dev)
    }
}

/// Unpack an installer, reporting progress the way `xtool sdk` prints it.
fn extract_xip(path: &Path, out: &Path) -> Result<Vec<String>> {
    let names = crate::xip::extract(path, out, |done, total| {
        if let Some(percent) = done.checked_mul(100).and_then(|n| n.checked_div(total)) {
            print!("\r[Extracting XIP] {percent}%");
        }
    })?;
    println!();
    Ok(names)
}

/// Unrecognised children of `Xcode.app/Contents`, for a copy we own.
///
/// Conservative on purpose: anything that a future xtool might need is kept, so
/// that in-place SDK updates keep working.
fn clean_up_xcode(app_dir: &Path) -> Result<()> {
    let contents = app_dir.join("Contents");
    let names: Vec<String> = std::fs::read_dir(&contents)?
        .map(|e| Ok(e?.file_name().to_string_lossy().into_owned()))
        .collect::<std::result::Result<_, Error>>()?;
    let missing: Vec<&str> = EXPECTED_XCODE_CHILDREN
        .iter()
        .copied()
        .filter(|child| !names.iter().any(|n| n == child))
        .collect();
    if !missing.is_empty() {
        return Err(Error::msg(format!(
            "Unrecognized xip layout: missing {}",
            missing.join(", ")
        )));
    }
    for name in names {
        if !EXPECTED_XCODE_CHILDREN.contains(&name.as_str()) {
            let path = contents.join(&name);
            if path.is_dir() {
                std::fs::remove_dir_all(path)?;
            } else {
                std::fs::remove_file(path)?;
            }
        }
    }
    Ok(())
}

/// The Mach-O linker the toolset's `ld64.lld` stands on: found on the
/// machine, never downloaded.
///
/// The linker beside a Swift toolchain is not it: that `lld` is built for
/// ELF, and refuses a Mach-O link with "does not support linking for
/// platform". The builder probes what the machine offers and keeps the
/// first that links - the one configured, the toolchain's, then `ld64.lld`
/// on `PATH`, which a Linux distribution ships with Mach-O enabled.
/// `probe_dir` is a scratch directory the caller owns.
pub fn macho_linker(overrides: &Overrides, probe_dir: &Path) -> Result<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(path) = &overrides.lld {
        candidates.push(path.clone());
    }
    if let Ok(swift) = crate::toolchain::swift_binary() {
        if let Ok(path) = crate::toolchain::driver(&swift, "ld64.lld") {
            candidates.push(path);
        }
    }
    if let Some(path) = crate::toolchain::which("ld64.lld") {
        candidates.push(path);
    }

    let found = candidates
        .iter()
        .find(|candidate| links_macho(candidate, probe_dir))
        .cloned();
    let _ = std::fs::remove_dir_all(probe_dir);
    found.ok_or_else(|| {
        Error::msg(
            "No Mach-O linker found.\n  The `ld64.lld` beside a Swift toolchain links ELF \
             only. Install your distribution's `lld` (Arch, Fedora: `lld`) - its `ld64.lld` \
             links Mach-O - or point XTOOL_LLD_MACHO at a linker that does.",
        )
    })
}

/// Ask a candidate to link a Mach-O object. A linker built for Apple's
/// platforms answers 0; one built for ELF alone refuses the platform, as the
/// toolchain's does.
fn links_macho(linker: &Path, probe_dir: &Path) -> bool {
    const PROBE_OBJECT: &[u8] = include_bytes!("../assets/ld64-probe-arm64-ios.o");

    let _ = std::fs::create_dir_all(probe_dir);
    let object = probe_dir.join("probe.o");
    let image = probe_dir.join("probe.dylib");
    if std::fs::write(&object, PROBE_OBJECT).is_err() {
        return false;
    }
    Command::new(linker)
        .args([
            "-arch",
            "arm64",
            "-dylib",
            "-platform_version",
            "ios",
            "13.0",
            "18.0",
            "-o",
            &image.to_string_lossy(),
            &object.to_string_lossy(),
        ])
        // A candidate built for ELF prints its refusal; discovery, not the
        // linker, is the thing to narrate.
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn set_mode(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    Ok(())
}

/// Wire one platform's macro plugins to xtool's own server: an empty
/// `lib<Module>.so` for each module [`crate::macros::MODULES`] names, which
/// registers the module with swiftc, and a `swift-plugin-server` script that
/// runs `exe`'s server. Apple's macros for those modules ship with Xcode
/// alone, as macOS binaries.
///
/// A build arms the platform again, so a rebuilt or moved xtool re-aims the
/// script, and an SDK from before the server - whose `plugins` was a link to
/// the toolchain's - takes the layout in place.
pub fn arm_macro_server(platform: &Path, exe: &Path) -> Result<()> {
    let usr = platform.join("Developer/usr");
    let plugins = usr.join("lib/swift/host/plugins");
    match std::fs::symlink_metadata(&plugins) {
        Ok(meta) if !meta.is_dir() => std::fs::remove_file(&plugins)?,
        _ => {}
    }
    std::fs::create_dir_all(&plugins)?;
    for module in crate::macros::MODULES {
        let marker = plugins.join(format!("lib{module}.so"));
        if !marker.is_file() {
            std::fs::write(&marker, "")?;
        }
    }
    let bin = usr.join("bin");
    let server = bin.join("swift-plugin-server");
    let swift = crate::toolchain::swift_binary().ok();
    let script = crate::macros::server_script(exe, swift.as_deref());
    if std::fs::read(&server).ok().as_deref() != Some(script.as_bytes()) {
        std::fs::create_dir_all(&bin)?;
        // Written beside and renamed over, so a compile that starts the
        // server meanwhile runs the old script or the new one, whole.
        let staged = bin.join(".swift-plugin-server.new");
        std::fs::write(&staged, &script)?;
        set_mode(&staged, 0o755)?;
        std::fs::rename(&staged, &server)?;
    }
    Ok(())
}

/// Create `link` pointing at `target`, replacing anything already there.
///
/// The builder copies Xcode's tree, where the name can be a real directory,
/// so clearing it must take down a directory whole; unlinking suits files
/// and links, and a directory refuses `unlink`.
fn symlink(link: &Path, target: &str) -> Result<()> {
    if let Some(parent) = link.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match std::fs::symlink_metadata(link) {
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(link)?,
        Ok(_) => {
            std::fs::remove_file(link)?;
        }
        Err(_) => {}
    }
    std::os::unix::fs::symlink(target, link)?;
    Ok(())
}

/// Where SwiftPM keeps its configuration, following Swift's own rule:
/// `$XDG_CONFIG_HOME/swiftpm`, else `~/.swiftpm`.
pub fn swiftpm_dir(
    environment: &BTreeMap<String, String>,
    home_directory: &Path,
) -> Result<PathBuf> {
    if let Some(config) = environment.get("XDG_CONFIG_HOME") {
        let path = Path::new(config);
        if !path.is_absolute() {
            return Err(Error::msg(format!(
                "XDG_CONFIG_HOME must be an absolute path: '{config}'"
            )));
        }
        return Ok(path.join("swiftpm"));
    }
    Ok(home_directory.join(".swiftpm"))
}

/// The directory SwiftPM scans for artifact bundles; installing here is what
/// makes `--swift-sdk darwin` resolve without registering anything.
pub fn swift_sdks_dir(
    environment: &BTreeMap<String, String>,
    home_directory: &Path,
) -> Result<PathBuf> {
    Ok(swiftpm_dir(environment, home_directory)?.join("swift-sdks"))
}

fn current_environment() -> BTreeMap<String, String> {
    std::env::vars().collect()
}

fn current_home() -> Result<PathBuf> {
    dirs::home_dir().ok_or_else(|| Error::msg("cannot find your home directory; set $HOME"))
}

/// How much of Xcode an installed bundle retains.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flavor {
    /// Too old to update: built before the slim/normal split.
    Legacy,
    /// Only the files xtool uses; cannot be updated in place.
    Slim,
    /// Retains a copy of Xcode.app, so it can be updated in place.
    Normal,
}

impl std::fmt::Display for Flavor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Legacy => "legacy",
            Self::Slim => "slim",
            Self::Normal => "normal",
        })
    }
}

/// An installed Darwin SDK bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DarwinSDK {
    pub bundle: PathBuf,
    pub version: String,
    pub flavor: Flavor,
}

impl DarwinSDK {
    /// Read a bundle, or `None` when the directory is not a Darwin SDK.
    pub fn new(bundle: &Path) -> Option<DarwinSDK> {
        let version = match std::fs::read(bundle.join("darwin-sdk-version.txt")) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).trim().to_owned(),
            Err(_) => {
                let name = bundle.file_name().map(|n| n.to_string_lossy().into_owned());
                match name.as_deref() {
                    Some("darwin.xtoolsdk")
                    | Some("darwin.artifactbundle")
                    | Some("darwin.artifactbundle.tmp") => "develop".to_owned(),
                    _ => return None,
                }
            }
        };
        let flavor = if version == "develop" {
            Flavor::Legacy
        } else if bundle.join("Xcode.app").is_dir() {
            Flavor::Normal
        } else {
            Flavor::Slim
        };
        Some(DarwinSDK {
            bundle: bundle.to_path_buf(),
            version,
            flavor,
        })
    }

    /// The bundle SwiftPM sees, when it exists.
    pub fn current() -> Result<Option<DarwinSDK>> {
        let bundle =
            swift_sdks_dir(&current_environment(), &current_home()?)?.join("darwin.artifactbundle");
        Ok(bundle.is_dir().then(|| DarwinSDK::new(&bundle)).flatten())
    }

    pub fn is_up_to_date(&self) -> bool {
        self.version == current_sdk_version()
    }

    /// Arm each platform the bundle carries for `exe`'s macro server; see
    /// [`arm_macro_server`].
    pub fn arm_macro_servers(&self, exe: &Path) -> Result<()> {
        for platform in ["iPhoneOS", "MacOSX", "iPhoneSimulator"] {
            let dir = self
                .bundle
                .join(format!("Developer/Platforms/{platform}.platform"));
            if dir.join("Developer/usr").is_dir() {
                arm_macro_server(&dir, exe)?;
            }
        }
        Ok(())
    }

    pub fn remove(&self) -> Result<()> {
        Ok(std::fs::remove_dir_all(&self.bundle)?)
    }
}

/// A bundle being built in SwiftPM's SDKs directory, moved into place by
/// [`TemporaryBundle::install`]. Removed on drop if installation never ran.
pub struct TemporaryBundle {
    pub url: PathBuf,
}

impl TemporaryBundle {
    pub fn prepare() -> Result<TemporaryBundle> {
        let sdks = swift_sdks_dir(&current_environment(), &current_home()?)?;
        std::fs::create_dir_all(&sdks)?;
        let bundle = sdks.join("darwin.artifactbundle.tmp");
        let _ = std::fs::remove_dir_all(&bundle);
        Ok(TemporaryBundle { url: bundle })
    }

    /// Take a prebuilt `darwin.xtoolsdk` bundle, as `xtool sdk build` writes it.
    pub fn adopt(&self, prebuilt: &Path) -> Result<()> {
        copy_item(prebuilt, &self.url)
    }

    /// Copy the host's clang resource headers in, because the intrinsics differ
    /// by LLVM version, then move the bundle onto its final path.
    pub async fn install(self) -> Result<()> {
        if DarwinSDK::new(&self.url).is_none() {
            return Err(Error::msg(format!(
                "Invalid Darwin SDK at '{}'",
                self.url.display()
            )));
        }
        add_host_clang_resource_dir(&self.url, None)?;
        let destination = self
            .url
            .parent()
            .ok_or_else(|| Error::msg("SDK path has no parent"))?
            .join("darwin.artifactbundle");
        let _ = std::fs::remove_dir_all(&destination);
        std::fs::rename(&self.url, &destination)?;
        Ok(())
    }
}

impl Drop for TemporaryBundle {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.url);
    }
}

/// The compiler's own headers, which the SDK deliberately does not carry.
///
/// Swift's importer reads them from the toolchain inside the bundle, at
/// `<swift resources>/clang/include`, so that is where they go - and they
/// belong to the clang built into the Swift toolchain, because the importer
/// parses them with the clang compiled into swiftc. The host's system clang
/// is free to be newer and its headers then fail to parse: its `arm_neon.h`
/// bit-casts a 4-byte `int` into a 16-byte `float32x4_t`, which breaks every
/// module that includes `<simd/simd.h>`. Without any headers the importer
/// resolves `<stddef.h>`, `<stdint.h>` and `<float.h>` to the SDK's copies,
/// which Apple's SDK maps to a module gated on a feature only Apple's clang
/// defines, so no module - and no bridging header - builds at all.
fn add_host_clang_resource_dir(sdk: &Path, headers: Option<&Path>) -> Result<()> {
    let headers = match headers {
        Some(dir) => dir.to_path_buf(),
        None => clang_resource_include()?,
    };
    copy_item(
        &headers,
        &sdk.join("Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift/clang/include"),
    )
}

/// The include directory of the clang built into the Swift toolchain.
fn clang_resource_include() -> Result<PathBuf> {
    let swift = crate::toolchain::swift_binary()?;
    let clang = crate::toolchain::driver(&swift, "clang")?;
    let output = Command::new(&clang).arg("-print-resource-dir").output()?;
    if !output.status.success() {
        return Err(Error::msg("`clang -print-resource-dir` failed"));
    }
    let resource = String::from_utf8_lossy(&output.stdout);
    let include = Path::new(resource.trim_end()).join("include");
    if include.is_dir() {
        Ok(include)
    } else {
        Err(Error::msg(format!(
            "`clang -print-resource-dir` names no headers at '{}'",
            include.display()
        )))
    }
}

#[cfg(test)]
mod path_tests {
    use super::*;

    #[test]
    fn triples_find_the_platform_sdk() {
        assert_eq!(sdk_key("arm64-apple-ios17.0"), "arm64-apple-ios");
        assert_eq!(sdk_key("arm64-apple-ios"), "arm64-apple-ios");
        assert_eq!(
            sdk_key("x86_64-apple-ios17.0-simulator"),
            "x86_64-apple-ios-simulator"
        );
        assert_eq!(sdk_key("arm64-apple-macosx15.0"), "arm64-apple-macosx");
    }

    /// A bundle written by the builder's own JSON, read back for a triple.
    #[test]
    fn a_bundle_names_its_sdk_resources_and_linker() {
        let root = tempfile::tempdir().unwrap();
        let bundle = root.path();
        std::fs::write(
            bundle.join("swift-sdk.json"),
            r#"{"schemaVersion":"4.0","targetTriples":{"arm64-apple-ios":{
                "sdkRootPath":"Developer/Platforms/iPhoneOS.platform/Developer/SDKs/iPhoneOS27.1.sdk",
                "includeSearchPaths":["Developer/Platforms/iPhoneOS.platform/Developer/usr/lib"],
                "librarySearchPaths":["Developer/Platforms/iPhoneOS.platform/Developer/usr/lib"],
                "swiftResourcesPath":"Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift",
                "swiftStaticResourcesPath":"Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift_static",
                "toolsetPaths":["toolset.json"]}}}"#,
        )
        .unwrap();
        std::fs::write(bundle.join("toolset.json"), toolset_json()).unwrap();
        let bin = bundle.join("toolset/bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("ld64.lld"), "#!/bin/sh\n").unwrap();
        std::fs::write(bin.join("llvm-lib"), "#!/bin/sh\n").unwrap();
        // The bundle's macro plugins, as the pair SwiftBuild's Swift jobs get.
        let macros = bundle.join("Developer/Platforms/iPhoneOS.platform/Developer/usr");
        std::fs::create_dir_all(macros.join("lib/swift/host/plugins")).unwrap();
        std::fs::create_dir_all(macros.join("bin")).unwrap();
        std::fs::write(macros.join("bin/swift-plugin-server"), "#!/bin/sh\n").unwrap();

        let paths = SdkPaths::for_triple(bundle, "arm64-apple-ios17.0").unwrap();
        assert_eq!(
            paths.sdk,
            bundle.join("Developer/Platforms/iPhoneOS.platform/Developer/SDKs/iPhoneOS27.1.sdk")
        );
        assert_eq!(
            paths.swift_resources,
            bundle.join("Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift")
        );
        assert_eq!(
            paths.includes,
            vec![bundle.join("Developer/Platforms/iPhoneOS.platform/Developer/usr/lib")]
        );
        assert_eq!(paths.libraries, paths.includes);
        assert_eq!(paths.tools_dir, bin);
        assert_eq!(paths.linker, Some(bin.join("ld64.lld")));
        assert_eq!(paths.librarian, Some(bin.join("llvm-lib")));
        // The bundle's macro plugins reach the build as the pair SwiftBuild's
        // Swift jobs get.
        assert_eq!(
            paths.macro_plugins,
            Some((
                macros.join("lib/swift/host/plugins"),
                macros.join("bin/swift-plugin-server")
            ))
        );

        // A bundle with no macro plugins names no pair.
        std::fs::remove_dir_all(bundle.join("Developer/Platforms/iPhoneOS.platform/Developer/usr"))
            .unwrap();
        assert_eq!(
            SdkPaths::for_triple(bundle, "arm64-apple-ios17.0")
                .unwrap()
                .macro_plugins,
            None
        );

        // A triple the bundle has no SDK for is an error, not a guess.
        assert!(SdkPaths::for_triple(bundle, "arm64-apple-tvos1.0").is_err());
    }

    #[test]
    fn clang_runtime_names_the_platform_library() {
        // compiler-rt's name for a platform, not the SDK's: an availability
        // check calls `___isPlatformVersionAtLeast`, and that symbol is in
        // these files, which no `.tbd` of the SDK lists.
        assert_eq!(
            clang_runtime("arm64-apple-ios"),
            Some("libclang_rt.ios.a"),
            "the deployment target is not part of the key"
        );
        assert_eq!(
            clang_runtime("arm64-apple-ios-simulator"),
            Some("libclang_rt.iossim.a")
        );
        assert_eq!(
            clang_runtime("x86_64-apple-macosx"),
            Some("libclang_rt.osx.a")
        );
        assert_eq!(clang_runtime("arm64_64-apple-watchos"), None);
    }

    #[test]
    fn a_broken_toolset_names_no_linker() {
        let root = tempfile::tempdir().unwrap();
        let toolset = root.path().join("toolset.json");
        std::fs::write(&toolset, "not json").unwrap();
        let (dir, linker, librarian) = toolset_paths(&toolset);
        assert_eq!(dir, root.path().join("bin"));
        assert_eq!(linker, None);
        assert_eq!(librarian, None);
    }
}

#[cfg(test)]
mod tests {
    use super::{LD64_TRAMPOLINE, LLVM_LIB_SHIM};
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    /// One directory per call, numbered: the tests run together in one
    /// process, and a clock with coarse ticks can name two fixtures the
    /// same - one test's cleanup then deletes the file the other is reading.
    fn fixture_dir(prefix: &str) -> PathBuf {
        static SEQUENCE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        std::env::temp_dir().join(format!(
            "xtool-{prefix}-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ))
    }

    /// Run a program the test just wrote. A freshly-written script on tmpfs
    /// can be reported busy by the exec that follows its write: the file is
    /// closed, yet the page cache flush races the spawn. Retry the exec, the
    /// way a launcher that runs its own freshly-installed tool must.
    fn spawn_fresh<S: AsRef<std::ffi::OsStr>>(program: &Path, args: &[S]) -> std::process::Output {
        let mut attempts = 0;
        loop {
            match std::process::Command::new(program).args(args).output() {
                Ok(output) => {
                    // The script itself execs a program the test wrote
                    // moments ago, and that exec answers busy the same way:
                    // retry the run, whose effects the script repeats.
                    if !output.status.success()
                        && String::from_utf8_lossy(&output.stderr).contains("Text file busy")
                        && attempts < 10
                    {
                        attempts += 1;
                        std::thread::sleep(std::time::Duration::from_millis(20));
                        continue;
                    }
                    return output;
                }
                Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && attempts < 10 => {
                    attempts += 1;
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(e) => panic!("{e}"),
            }
        }
    }

    /// Run the trampoline against a linker that prints its arguments, and
    /// return them with the fixture SDK's path written as `@sdk`.
    fn link(args: &[&str]) -> String {
        let dir = fixture_dir("trampoline");
        let bin = dir.join("bin");
        std::fs::create_dir_all(bin.join("orig")).unwrap();
        std::fs::create_dir_all(dir.join("iPhoneOS.sdk")).unwrap();
        std::fs::write(
            dir.join("iPhoneOS.sdk/SDKSettings.json"),
            r#"{"DisplayName":"iOS 27.1","Version":"27.1"}"#,
        )
        .unwrap();

        for name in ["ld64.lld", "orig/ld64.lld"] {
            std::fs::create_dir_all(bin.join(name).parent().unwrap()).unwrap();
        }
        std::fs::write(bin.join("ld64.lld"), LD64_TRAMPOLINE).unwrap();
        std::fs::write(bin.join("orig/ld64.lld"), "#!/bin/sh\necho \"$@\"\n").unwrap();
        for name in ["ld64.lld", "orig/ld64.lld"] {
            std::fs::set_permissions(bin.join(name), std::fs::Permissions::from_mode(0o755))
                .unwrap();
        }

        let sdk = dir.join("iPhoneOS.sdk");
        let args: Vec<String> = args
            .iter()
            .map(|a| a.replace("@sdk", &sdk.to_string_lossy()))
            .collect();
        let output = spawn_fresh(&bin.join("ld64.lld"), &args);
        assert!(
            output.status.success(),
            "{:?}",
            String::from_utf8_lossy(&output.stderr)
        );

        let printed = String::from_utf8(output.stdout).unwrap().trim().to_owned();
        let _ = std::fs::remove_dir_all(&dir);
        printed.replace(&sdk.to_string_lossy().to_string(), "@sdk")
    }

    #[test]
    fn a_legacy_version_min_becomes_the_platform_version_lld_wants() {
        // The job clang's driver builds when it is told `-fuse-ld=<trampoline>`.
        let args = link(&[
            "-dynamic",
            "-arch",
            "arm64",
            "-iphoneos_version_min",
            "11.0.0",
            "-syslibroot",
            "@sdk",
            "-o",
            "t.out",
            "t.o",
            "-lSystem",
        ]);
        assert_eq!(
            args,
            "-dynamic -arch arm64 -syslibroot @sdk -o t.out t.o -lSystem \
             -platform_version ios 11.0.0 27.1"
        );
    }

    #[test]
    fn a_platform_version_from_the_driver_is_left_alone() {
        // Swift's driver passes it, with the SDK version it read itself.
        let args = link(&[
            "-arch",
            "arm64",
            "-platform_version",
            "ios",
            "15.0",
            "18.0",
            "-o",
            "t.out",
            "t.o",
        ]);
        assert_eq!(
            args,
            "-arch arm64 -platform_version ios 15.0 18.0 -o t.out t.o"
        );
    }

    #[test]
    fn a_link_with_no_version_at_all_is_passed_through() {
        let args = link(&["-arch", "arm64", "-o", "t.out", "t.o"]);
        assert_eq!(args, "-arch arm64 -o t.out t.o");
    }

    /// The librarian in a bin directory, with binutils' `ar` standing in for
    /// the `llvm-ar` of the toolset's: it reads the archives these tests
    /// write, and answers `crs` the same way.
    fn librarian(bin: &Path) -> PathBuf {
        std::fs::create_dir_all(bin).unwrap();
        let llvm_lib = bin.join("llvm-lib");
        std::fs::write(&llvm_lib, LLVM_LIB_SHIM).unwrap();
        std::fs::set_permissions(&llvm_lib, std::fs::Permissions::from_mode(0o755)).unwrap();
        let ar = std::env::split_paths(&std::env::var_os("PATH").expect("PATH"))
            .map(|dir| dir.join("ar"))
            .find(|ar| ar.is_file())
            .expect("binutils ar on PATH");
        std::os::unix::fs::symlink(&ar, bin.join("llvm-ar")).unwrap();
        llvm_lib
    }

    #[test]
    fn the_librarian_writes_the_empty_archive_a_job_with_no_objects_names() {
        // Xcode's Libtool job for the wrapper product of a binary target:
        // no objects of its own. Real libtool answers the empty list with
        // an empty archive, and the librarian writes exactly that - it
        // merges no member from the archive a `-l` flag happens to name,
        // because code a build did not compile has no place in its product.
        let dir = fixture_dir("libtool");
        let products = dir.join("products");
        std::fs::create_dir_all(&products).unwrap();
        std::fs::write(
            products.join("core_ffi.c"),
            "int core_ffi(void) { return 42; }\n",
        )
        .unwrap();
        let built = std::process::Command::new("ar")
            .args(["rcs", "libcore_ffi.a", "core_ffi.c"])
            .current_dir(&products)
            .status()
            .unwrap();
        assert!(built.success());

        let llvm_lib = librarian(&dir.join("bin"));
        let filelist = dir.join("list");
        std::fs::write(&filelist, "").unwrap();
        let output = dir.join("libLibCoreFfi.a");
        let dependency_info = dir.join("dep");
        let run = spawn_fresh(
            &llvm_lib,
            &[
                "-static",
                "-arch_only",
                "arm64",
                "-D",
                "-syslibroot",
                "/nonexistent.sdk",
                &format!("-L{}", products.display()),
                "-filelist",
                &filelist.to_string_lossy(),
                "-no_warning_for_no_symbols",
                "-lcore_ffi",
                "-dependency_info",
                &dependency_info.to_string_lossy(),
                "-o",
                &output.to_string_lossy(),
            ],
        );
        assert!(
            run.status.success(),
            "{}",
            String::from_utf8_lossy(&run.stderr)
        );

        // The archive is empty: the format's magic and no member, not the
        // member of a library the job's own -l flag named.
        let listed = std::process::Command::new("ar")
            .arg("t")
            .arg(&output)
            .output()
            .unwrap();
        assert!(listed.status.success());
        let members = String::from_utf8_lossy(&listed.stdout);
        assert!(
            members.trim().is_empty(),
            "the librarian merged {members:?} into a job that named none"
        );
        // The dependency file is ld64 records the driver reads: a version
        // record opens it, and no input follows, every name of an archive
        // that carries none.
        let bytes = std::fs::read(&dependency_info).unwrap();
        assert_eq!(bytes.first(), Some(&0), "{bytes:?}");
        assert!(bytes.windows(7).any(|w| w == b"libtool"), "{bytes:?}");
        assert!(!bytes.contains(&0x10), "{bytes:?}");
        assert_eq!(bytes.last(), Some(&0), "{bytes:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_librarian_writes_an_empty_archive_when_nothing_is_named() {
        // Real libtool writes the empty archive the job names, with
        // `-no_warning_for_no_symbols` saying no one minds.
        let dir = fixture_dir("libtool");
        let llvm_lib = librarian(&dir.join("bin"));
        let filelist = dir.join("list");
        std::fs::write(&filelist, "").unwrap();
        let output = dir.join("out.a");
        let run = spawn_fresh(
            &llvm_lib,
            &[
                "-static",
                "-filelist",
                &filelist.to_string_lossy(),
                "-no_warning_for_no_symbols",
                "-o",
                &output.to_string_lossy(),
            ],
        );
        assert!(
            run.status.success(),
            "{}",
            String::from_utf8_lossy(&run.stderr)
        );
        assert_eq!(std::fs::read(&output).unwrap(), b"!<arch>\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_librarian_archives_the_objects_a_job_names() {
        // The job of a target that compiles sources. xtool's archive step
        // names its objects on the command line; they reach the archive, and
        // the dependency file records each.
        let dir = fixture_dir("librarian");
        let llvm_lib = librarian(&dir.join("bin"));
        let objects = dir.join("objects");
        std::fs::create_dir_all(&objects).unwrap();
        let first = objects.join("first.o");
        let second = objects.join("second.o");
        std::fs::write(&first, b"one").unwrap();
        std::fs::write(&second, b"two").unwrap();
        let output = dir.join("out.a");
        let dependency_info = dir.join("dep");
        let run = spawn_fresh(
            &llvm_lib,
            &[
                "-static",
                "-o",
                &output.to_string_lossy(),
                &first.to_string_lossy(),
                &second.to_string_lossy(),
                "-dependency_info",
                &dependency_info.to_string_lossy(),
            ],
        );
        assert!(
            run.status.success(),
            "{}",
            String::from_utf8_lossy(&run.stderr)
        );

        // binutils' `ar`, the fixture's stand-in for llvm-ar, lists them.
        let listed = std::process::Command::new("ar")
            .arg("t")
            .arg(&output)
            .output()
            .unwrap();
        assert!(listed.status.success());
        let members = String::from_utf8_lossy(&listed.stdout);
        let names: Vec<String> = members
            .lines()
            .map(|line| {
                Path::new(line)
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(names, ["first.o", "second.o"]);

        // The dependency file: the version record, then one input record per
        // object - opcode, flags, name, NUL.
        let bytes = std::fs::read(&dependency_info).unwrap();
        assert_eq!(bytes.first(), Some(&0), "{bytes:?}");
        for object in [&first, &second] {
            let record = format!("\u{1}\u{1}{}\0", object.display());
            assert!(
                bytes.windows(record.len()).any(|w| w == record.as_bytes()),
                "{object:?} is not recorded in {bytes:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    use super::{
        active_version, apply_saved_selection, copy_sdks, normalize_base, read_selection,
        sdk_name_of, sdks_dir, selection_path, use_version, versions, Platform, SdkDefinition,
        Triple,
    };
    use std::collections::BTreeMap;

    /// A bundle as the builder leaves it: the base's SDK is a real directory
    /// under the versionless name, and the triple names its versioned alias.
    fn pool_bundle(root: &Path, name: &str, version: &str) -> PathBuf {
        let bundle = root.join(name);
        std::fs::create_dir_all(&bundle).unwrap();
        let mut target_triples = BTreeMap::new();
        for platform in Platform::ALL {
            let dir = sdks_dir(&bundle, platform);
            let versionless = format!("{}.sdk", platform.platform_dir());
            let versioned = sdk_name_of(platform, version);
            std::fs::create_dir_all(dir.join(&versionless).join("usr/lib/swift")).unwrap();
            std::os::unix::fs::symlink(&versionless, dir.join(&versioned)).unwrap();
            let prefix = format!(
                "Developer/Platforms/{}.platform/Developer/SDKs/",
                platform.platform_dir()
            );
            let developer = format!(
                "Developer/Platforms/{}.platform/Developer",
                platform.platform_dir()
            );
            for triple in platform.triples() {
                target_triples.insert(
                    (*triple).to_owned(),
                    Triple {
                        sdk_root_path: format!("{prefix}{versioned}"),
                        include_search_paths: vec![format!("{developer}/usr/lib")],
                        library_search_paths: vec![
                            format!("{prefix}{versioned}/usr/lib/swift"),
                            format!("{developer}/usr/lib"),
                        ],
                        swift_resources_path: "Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift"
                            .to_owned(),
                        swift_static_resources_path: "Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift_static"
                            .to_owned(),
                        toolset_paths: vec!["toolset.json".to_owned()],
                    },
                );
            }
        }
        std::fs::write(
            bundle.join("swift-sdk.json"),
            serde_json::to_vec(&SdkDefinition {
                schema_version: "4.0".to_owned(),
                target_triples,
            })
            .unwrap(),
        )
        .unwrap();
        bundle
    }

    /// The pool grows: an import lays its tree beside the base's SDK, the base
    /// takes its version's name, and the newest version answers until a choice
    /// says otherwise.
    #[test]
    fn the_pool_keeps_every_import_and_builds_with_the_newest() {
        let root = tempfile::tempdir().unwrap();
        let bundle = pool_bundle(root.path(), "darwin.artifactbundle", "27.0");
        // A source Xcode keeps its SDK real under the versioned name and
        // points the versionless name at it.
        let source = root.path().join("sdk-source");
        std::fs::create_dir_all(source.join("MacOSX11.4.sdk/usr/lib/swift")).unwrap();
        std::os::unix::fs::symlink("MacOSX11.4.sdk", source.join("MacOSX.sdk")).unwrap();

        normalize_base(&bundle, Platform::MacOS).unwrap();
        copy_sdks(
            &source,
            &sdks_dir(&bundle, Platform::MacOS),
            Platform::MacOS,
        )
        .unwrap();

        assert_eq!(
            versions(&bundle, Platform::MacOS).unwrap(),
            ["27.0", "11.4"]
        );
        assert_eq!(active_version(&bundle, Platform::MacOS).unwrap(), "27.0");
        // The base's SDK kept its data under its own name: the move took the
        // real directory, not the archive's alias.
        let dir = sdks_dir(&bundle, Platform::MacOS);
        assert!(std::fs::symlink_metadata(dir.join("MacOSX27.0.sdk"))
            .unwrap()
            .is_dir());
        assert!(std::fs::symlink_metadata(dir.join("MacOSX11.4.sdk"))
            .unwrap()
            .is_dir());
    }

    /// `use` names one version: the triple, the link scripts read and the
    /// saved file all move to it, and a version the pool does not hold is
    /// refused.
    #[test]
    fn use_repoints_the_triple_the_link_and_the_saved_file() {
        let root = tempfile::tempdir().unwrap();
        let bundle = pool_bundle(root.path(), "darwin.artifactbundle", "27.0");
        normalize_base(&bundle, Platform::MacOS).unwrap();
        // An 11-era SDK, which ships no swift libraries of its own.
        std::fs::create_dir_all(sdks_dir(&bundle, Platform::MacOS).join("MacOSX11.4.sdk")).unwrap();

        use_version(&bundle, Platform::MacOS, "11.4").unwrap();

        assert_eq!(active_version(&bundle, Platform::MacOS).unwrap(), "11.4");
        let dir = sdks_dir(&bundle, Platform::MacOS);
        assert_eq!(
            std::fs::read_link(dir.join("MacOSX.sdk")).unwrap(),
            Path::new("MacOSX11.4.sdk")
        );
        assert_eq!(
            read_selection(&selection_path(&bundle)).unwrap()["macosx"],
            "11.4"
        );
        let definition: SdkDefinition =
            serde_json::from_slice(&std::fs::read(bundle.join("swift-sdk.json")).unwrap()).unwrap();
        let macos = &definition.target_triples["arm64-apple-macosx"];
        assert!(macos.sdk_root_path.ends_with("MacOSX11.4.sdk"));
        // An SDK with no swift libraries of its own keeps the search path it
        // was given, which is the only one naming a directory that exists.
        assert!(macos.library_search_paths[0].ends_with("MacOSX27.0.sdk/usr/lib/swift"));

        // A version the pool does not hold is no choice, and nothing moves.
        assert!(use_version(&bundle, Platform::MacOS, "9.9").is_err());
        assert_eq!(active_version(&bundle, Platform::MacOS).unwrap(), "11.4");
        assert_eq!(
            read_selection(&selection_path(&bundle)).unwrap()["macosx"],
            "11.4"
        );
    }

    /// A rebuilt bundle keeps the pool's choice: install and update write a
    /// fresh `swift-sdk.json`, and the saved version answers again — while a
    /// version the new bundle does not hold is dropped, and its platform
    /// follows the pool's newest.
    #[test]
    fn a_rebuilt_bundle_re_applies_the_saved_choice() {
        let root = tempfile::tempdir().unwrap();
        let bundle = pool_bundle(root.path(), "darwin.artifactbundle", "27.0");
        normalize_base(&bundle, Platform::MacOS).unwrap();
        std::fs::create_dir_all(sdks_dir(&bundle, Platform::MacOS).join("MacOSX11.4.sdk")).unwrap();
        use_version(&bundle, Platform::MacOS, "11.4").unwrap();
        // A saved version no rebuilt bundle holds, for a platform the user
        // never chose.
        std::fs::write(
            selection_path(&bundle),
            r#"{"iphoneos":"9.9","macosx":"11.4"}"#,
        )
        .unwrap();

        // install(): a brand new bundle in SwiftPM's SDKs directory, built
        // from an Xcode that ships 27.0, carrying the pool's trees over.
        let rebuilt = pool_bundle(root.path(), "next.artifactbundle", "27.0");
        copy_sdks(
            &sdks_dir(&bundle, Platform::MacOS),
            &sdks_dir(&rebuilt, Platform::MacOS),
            Platform::MacOS,
        )
        .unwrap();
        apply_saved_selection(&rebuilt).unwrap();

        assert_eq!(active_version(&rebuilt, Platform::MacOS).unwrap(), "11.4");
        // 9.9 was never imported: iphoneos follows the pool's newest.
        assert_eq!(active_version(&rebuilt, Platform::PhoneOs).unwrap(), "27.0");
        assert_eq!(
            read_selection(&selection_path(&rebuilt)).unwrap()["macosx"],
            "11.4"
        );
    }

    /// An SDK from before xtool's macro server links `plugins` and the
    /// server to the toolchain's: a build arms it in place, and arms it
    /// again for another xtool, with nothing but the script changing.
    #[test]
    fn a_build_arms_the_macro_server_in_place() {
        let root = tempfile::tempdir().unwrap();
        let platform = root.path().join("iPhoneOS.platform");
        let usr = platform.join("Developer/usr");
        let toolchain = root.path().join("toolchain/plugins");
        std::fs::create_dir_all(&toolchain).unwrap();
        std::fs::write(toolchain.join("libObservationMacros.so"), "real").unwrap();
        std::fs::create_dir_all(usr.join("lib/swift/host")).unwrap();
        std::os::unix::fs::symlink(&toolchain, usr.join("lib/swift/host/plugins")).unwrap();
        std::fs::create_dir_all(usr.join("bin")).unwrap();
        std::os::unix::fs::symlink(
            "/usr/bin/swift-plugin-server",
            usr.join("bin/swift-plugin-server"),
        )
        .unwrap();

        super::arm_macro_server(&platform, Path::new("/opt/xtool/bin/xtool")).unwrap();
        let plugins = usr.join("lib/swift/host/plugins");
        assert!(std::fs::symlink_metadata(&plugins).unwrap().is_dir());
        for module in crate::macros::MODULES {
            assert!(plugins.join(format!("lib{module}.so")).is_file());
        }
        // The toolchain's own plugins are where they were.
        assert!(toolchain.join("libObservationMacros.so").is_file());
        let server = usr.join("bin/swift-plugin-server");
        assert!(!std::fs::symlink_metadata(&server)
            .unwrap()
            .file_type()
            .is_symlink());
        // The script names the toolchain this build found, for the
        // compiler starts the server with an empty environment.
        let swift = crate::toolchain::swift_binary().ok();
        let script = std::fs::read_to_string(&server).unwrap();
        assert_eq!(
            script,
            crate::macros::server_script(Path::new("/opt/xtool/bin/xtool"), swift.as_deref())
        );
        assert!(script.ends_with("exec '/opt/xtool/bin/xtool' __swift-plugin-server \"$@\"\n"));

        super::arm_macro_server(&platform, Path::new("/home/me/it's/xtool")).unwrap();
        assert!(std::fs::read_to_string(&server)
            .unwrap()
            .ends_with("exec '/home/me/it'\\''s/xtool' __swift-plugin-server \"$@\"\n"));
        assert_eq!(std::fs::read_dir(usr.join("bin")).unwrap().count(), 1);
    }
}
