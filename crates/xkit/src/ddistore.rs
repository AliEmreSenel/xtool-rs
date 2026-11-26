//! The developer disk images xtool keeps, and where they come from.
//!
//! A device serves its debugger, and launches apps for one, once Apple's
//! developer image is mounted on it. iOS 17 and later take one *personalized*
//! image for every device, mounted with a ticket Apple issues for each mount.
//! Earlier releases take the *classic* image of their own release, with its
//! signature. Both come only with Xcode:
//!
//! - the personalized image inside `Contents/Resources/Packages/
//!   XcodeSystemResources.pkg`, as `Library/Developer/CoreDevice/
//!   CandidateDDIs/iOS_DDI.dmg`, a disk image whose `Restore` folder holds the
//!   manifest, the image and its trust cache (Xcode 15 and later);
//! - the classic ones under `Contents/Developer/Platforms/
//!   iPhoneOS.platform/DeviceSupport/<release>/` (Xcode 14 and earlier).
//!
//! [`harvest`] reads them straight out of whatever the user has: an Xcode
//! `.xip`, `.dmg` or `.app`, the package, the disk image, or a `Restore`
//! folder. Nothing is unpacked to a folder of its own: archives stream, and
//! at most one developer image is held in memory. Only what a mount reads is
//! kept, in [`dir`]: `personalized/<build>/` (the manifest and the image and
//! trust cache it names) and `classic/<release>/` (the image and its
//! signature).

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use plist::Value;

use crate::{Error, Result};

/// Where an Xcode keeps the package with the personalized developer images.
const PACKAGE: &str = "Contents/Resources/Packages/XcodeSystemResources.pkg";
/// The personalized iOS image inside the package's payload.
const PERSONALIZED_IMAGE: &str = "Library/Developer/CoreDevice/CandidateDDIs/iOS_DDI.dmg";
/// Where an Xcode keeps the classic images, one folder per release.
const DEVICE_SUPPORT: &str = "Contents/Developer/Platforms/iPhoneOS.platform/DeviceSupport/";
const CLASSIC_FILES: [&str; 2] = ["DeveloperDiskImage.dmg", "DeveloperDiskImage.dmg.signature"];

/// The store: `ddi` in xtool's data directory. Images an older xtool left in
/// its cache move here the first time it is asked for.
pub fn dir() -> Result<PathBuf> {
    let dir = crate::paths::data_dir()?.join("ddi");
    if let Ok(cache) = crate::paths::cache() {
        let legacy = cache.join("ddi");
        if legacy.is_dir() {
            migrate(&legacy, &dir)?;
        }
    }
    Ok(dir)
}

/// What one harvest stored.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Harvest {
    /// Personalized image builds, such as `27A9275`.
    pub personalized: Vec<String>,
    /// Classic image releases, as Xcode names them: `5.1`, `6.1 (10B141)`.
    pub classic: Vec<String>,
}

impl Harvest {
    pub fn is_empty(&self) -> bool {
        self.personalized.is_empty() && self.classic.is_empty()
    }

    fn add(&mut self, other: Harvest) {
        for build in other.personalized {
            if !self.personalized.contains(&build) {
                self.personalized.push(build);
            }
        }
        for release in other.classic {
            if !self.classic.contains(&release) {
                self.classic.push(release);
            }
        }
    }

    /// One line for a person: what was stored.
    pub fn describe(&self) -> String {
        let mut parts = Vec::new();
        if !self.personalized.is_empty() {
            parts.push(format!(
                "personalized {} (iOS 17 and later)",
                self.personalized.join(", ")
            ));
        }
        if !self.classic.is_empty() {
            parts.push(format!("classic for iOS {}", self.classic.join(", ")));
        }
        if parts.is_empty() {
            "none".to_owned()
        } else {
            parts.join("; ")
        }
    }
}

/// Whether an archive member (as an Xcode archive names it,
/// `Xcode.app/Contents/...`) is one [`harvest`] reads.
pub fn is_member(name: &str) -> bool {
    let inside = inside_app(name);
    inside == PACKAGE || classic_member(inside).is_some()
}

/// Store the developer images `path` holds, whatever it is: an Xcode `.xip`,
/// `.dmg` or `.app`, `XcodeSystemResources.pkg`, `iOS_DDI.dmg`, or a `Restore`
/// folder.
pub fn harvest(path: &Path) -> Result<Harvest> {
    if path.is_dir() {
        for restore in [path.to_path_buf(), path.join("Restore")] {
            if restore.join("BuildManifest.plist").is_file() {
                return Ok(Harvest {
                    personalized: vec![store_restore(read_restore(&restore)?)?],
                    ..Default::default()
                });
            }
        }
        if path.join("Contents").is_dir() {
            return harvest_app(path);
        }
        return Err(Error::msg(format!(
            "{} is neither an Xcode.app nor a developer image's Restore folder",
            path.display()
        )));
    }
    if crate::xip::is_package(path) {
        let file = std::fs::File::open(path)?;
        let size = file.metadata()?.len();
        return Ok(Harvest {
            personalized: harvest_package(&mut std::io::BufReader::new(file), size)?,
            ..Default::default()
        });
    }
    if crate::dmg::is_image(path) {
        let mut image = crate::dmg::Image::open(path)?;
        return harvest_disk_image(&mut image);
    }
    if crate::sdk::Input::detect(path).is_ok_and(|input| matches!(input, crate::sdk::Input::Xip(_)))
    {
        return harvest_xip(path);
    }
    Err(Error::msg(format!(
        "{} holds no developer image xtool reads: give it an Xcode .xip, .dmg or .app, \
         XcodeSystemResources.pkg, iOS_DDI.dmg or a Restore folder",
        path.display()
    )))
}

/// The developer images of an unpacked Xcode.
pub fn harvest_app(app: &Path) -> Result<Harvest> {
    let mut found = Harvest::default();
    let package = app.join(PACKAGE);
    if package.is_file() {
        let file = std::fs::File::open(&package)?;
        let size = file.metadata()?.len();
        found.personalized = harvest_package(&mut std::io::BufReader::new(file), size)?;
    }
    if let Ok(releases) = std::fs::read_dir(app.join(DEVICE_SUPPORT)) {
        for release in releases.flatten() {
            let name = release.file_name().to_string_lossy().into_owned();
            for file in CLASSIC_FILES {
                let from = release.path().join(file);
                if from.is_file() {
                    store_classic(&name, file, &std::fs::read(&from)?)?;
                    if !found.classic.contains(&name) {
                        found.classic.push(name.clone());
                    }
                }
            }
        }
    }
    found.classic.sort_by_key(|r| release_key(r));
    Ok(found)
}

/// One pass over an Xcode archive: the package streams through the
/// package reader, the classic images to their folders.
fn harvest_xip(path: &Path) -> Result<Harvest> {
    let mut found = Harvest::default();
    crate::xip::visit_matching(path, &is_member, &mut |name, member| {
        let inside = inside_app(name);
        if inside == PACKAGE {
            let crate::xip::Member::Data(reader, size) = member else {
                return Err(Error::msg("the archive keeps its package as a link"));
            };
            found.add(Harvest {
                personalized: harvest_package(reader, size)?,
                ..Default::default()
            });
        } else if let Some((release, file)) = classic_member(inside) {
            // A release's image can be the same file as another's: the
            // archive keeps it once, and the stored copy is read back.
            let bytes = match member {
                crate::xip::Member::Data(reader, size) => {
                    let mut bytes = Vec::with_capacity(size as usize);
                    reader.read_to_end(&mut bytes)?;
                    bytes
                }
                crate::xip::Member::Same(original) => {
                    let (from, name) = classic_member(inside_app(original))
                        .ok_or_else(|| Error::msg(format!("{name} links to {original}")))?;
                    std::fs::read(dir()?.join("classic").join(from).join(name))?
                }
            };
            store_classic(release, file, &bytes)?;
            found.add(Harvest {
                classic: vec![release.to_owned()],
                ..Default::default()
            });
        }
        Ok(())
    })?;
    found.classic.sort_by_key(|r| release_key(r));
    Ok(found)
}

/// A disk image: an older Xcode's, carrying classic images, or `iOS_DDI.dmg`
/// itself, whose volume holds a `Restore` folder.
fn harvest_disk_image<S: Read + std::io::Seek>(
    image: &mut crate::dmg::Image<S>,
) -> Result<Harvest> {
    let mut found = Harvest::default();
    let mut restore = BTreeMap::new();
    crate::dmg::visit_matching(
        image,
        &|path| path.starts_with("Restore/") || classic_member(inside_app(path)).is_some(),
        &mut |path, bytes| {
            if let Some(file) = path.strip_prefix("Restore/") {
                restore.insert(file.to_owned(), bytes);
            } else if let Some((release, file)) = classic_member(inside_app(path)) {
                store_classic(release, file, &bytes)?;
                if !found.classic.iter().any(|r| r == release) {
                    found.classic.push(release.to_owned());
                }
            }
            Ok(())
        },
    )?;
    if restore.contains_key("BuildManifest.plist") {
        found.personalized.push(store_restore(restore)?);
    }
    found.classic.sort_by_key(|r| release_key(r));
    Ok(found)
}

/// `XcodeSystemResources.pkg`, as it streams: its payload's `iOS_DDI.dmg` is
/// read into memory and its `Restore` folder stored.
fn harvest_package(reader: &mut dyn Read, size: u64) -> Result<Vec<String>> {
    let mut builds = Vec::new();
    crate::xip::visit_package(
        reader,
        size,
        &|name| name == PERSONALIZED_IMAGE,
        &mut |_, member| {
            let crate::xip::Member::Data(image, size) = member else {
                return Err(Error::msg("the package keeps iOS_DDI.dmg as a link"));
            };
            let mut bytes = Vec::with_capacity(size as usize);
            image.read_to_end(&mut bytes)?;
            let mut image = crate::dmg::Image::from_bytes(bytes, "iOS_DDI.dmg")?;
            builds.extend(harvest_disk_image(&mut image)?.personalized);
            Ok(())
        },
    )?;
    Ok(builds)
}

/// The files of a `Restore` folder on disk that a mount reads.
fn read_restore(dir: &Path) -> Result<BTreeMap<String, Vec<u8>>> {
    let manifest = std::fs::read(dir.join("BuildManifest.plist"))?;
    let mut files = BTreeMap::new();
    for path in needed_files(&manifest)? {
        files.insert(path.clone(), std::fs::read(dir.join(&path))?);
    }
    files.insert("BuildManifest.plist".to_owned(), manifest);
    Ok(files)
}

/// The files a personalized mount reads, by the manifest: every identity's
/// image and trust cache. The manifest carries other images for other kinds
/// of mount, which xtool does not make.
fn needed_files(manifest: &[u8]) -> Result<Vec<String>> {
    let value = Value::from_reader(std::io::Cursor::new(manifest))
        .map_err(|e| Error::msg(format!("the developer image manifest is unreadable: {e}")))?;
    let mut paths = Vec::new();
    for identity in value
        .as_dictionary()
        .and_then(|d| d.get("BuildIdentities"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let manifest = identity
            .as_dictionary()
            .and_then(|d| d.get("Manifest"))
            .and_then(Value::as_dictionary);
        for key in ["PersonalizedDMG", "LoadableTrustCache"] {
            let path = manifest
                .and_then(|m| m.get(key))
                .and_then(Value::as_dictionary)
                .and_then(|e| e.get("Info"))
                .and_then(Value::as_dictionary)
                .and_then(|i| i.get("Path"))
                .and_then(Value::as_string);
            if let Some(path) = path {
                if safe_relative(path) && !paths.iter().any(|p| p == path) {
                    paths.push(path.to_owned());
                }
            }
        }
    }
    if paths.is_empty() {
        return Err(Error::msg(
            "the developer image manifest names no personalized image",
        ));
    }
    Ok(paths)
}

/// Keep a personalized image: the manifest and the files it names, under the
/// manifest's own build. The folder is written whole, then put in place.
fn store_restore(files: BTreeMap<String, Vec<u8>>) -> Result<String> {
    let manifest = files
        .get("BuildManifest.plist")
        .ok_or_else(|| Error::msg("the developer image has no BuildManifest.plist"))?;
    let build = Value::from_reader(std::io::Cursor::new(manifest))
        .ok()
        .and_then(|v| {
            v.as_dictionary()?
                .get("ProductBuildVersion")?
                .as_string()
                .map(str::to_owned)
        })
        .filter(|b| !b.is_empty() && b.chars().all(|c| c.is_ascii_alphanumeric()))
        .ok_or_else(|| Error::msg("the developer image manifest names no build"))?;
    let mut keep = needed_files(manifest)?;
    keep.push("BuildManifest.plist".to_owned());
    let root = dir()?.join("personalized");
    let partial = root.join(format!(".{build}.partial"));
    let _ = std::fs::remove_dir_all(&partial);
    for path in &keep {
        let bytes = files.get(path).ok_or_else(|| {
            Error::msg(format!(
                "the developer image's Restore folder has no {path}"
            ))
        })?;
        let dest = partial.join(path);
        std::fs::create_dir_all(dest.parent().expect("a joined path has a parent"))?;
        std::fs::write(&dest, bytes)?;
    }
    let dest = root.join(&build);
    let _ = std::fs::remove_dir_all(&dest);
    std::fs::rename(&partial, &dest)?;
    Ok(build)
}

fn store_classic(release: &str, file: &str, bytes: &[u8]) -> Result<()> {
    if release.contains('/') || release.starts_with('.') {
        return Err(Error::msg(format!("{release} is no release name")));
    }
    let dest = dir()?.join("classic").join(release);
    std::fs::create_dir_all(&dest)?;
    std::fs::write(dest.join(file), bytes)?;
    Ok(())
}

/// The personalized image for a device, by its board and chip: the newest
/// stored build whose manifest names that pair.
pub fn personalized_for(board: u64, chip: u64) -> Result<Option<PathBuf>> {
    let mut builds = personalized_builds()?;
    builds.sort_by_key(|(b, _)| std::cmp::Reverse(build_key(b)));
    for (_, path) in builds {
        let Ok(value) = Value::from_file(path.join("BuildManifest.plist")) else {
            continue;
        };
        let names = value
            .as_dictionary()
            .and_then(|d| d.get("BuildIdentities"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_dictionary)
            .any(|id| {
                number(id.get("ApBoardID")) == Some(board)
                    && number(id.get("ApChipID")) == Some(chip)
            });
        if names {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

/// The classic image for a device running `version` (`5.1.1`): the one of
/// its major and minor release, `5.1`, or a build-named `6.1 (10B141)`.
pub fn classic_for(version: &str) -> Result<Option<PathBuf>> {
    Ok(classic_in(&dir()?.join("classic"), version))
}

fn classic_in(dir: &Path, version: &str) -> Option<PathBuf> {
    let mut parts = version.split('.');
    let release = format!(
        "{}.{}",
        parts.next().unwrap_or("0"),
        parts.next().unwrap_or("0")
    );
    let mut found: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|path| {
            path.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .is_some_and(|name| {
                    name == version || name == release || name.starts_with(&format!("{release} ("))
                })
        })
        .map(|path| path.join(CLASSIC_FILES[0]))
        .filter(|image| image.is_file())
        .collect();
    found.sort();
    found.pop()
}

/// Every stored image: the personalized builds and the classic releases.
pub fn stored() -> Result<Harvest> {
    let mut personalized: Vec<String> =
        personalized_builds()?.into_iter().map(|(b, _)| b).collect();
    personalized.sort_by_key(|b| std::cmp::Reverse(build_key(b)));
    let mut classic: Vec<String> = std::fs::read_dir(dir()?.join("classic"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().join(CLASSIC_FILES[0]).is_file())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    classic.sort_by_key(|r| release_key(r));
    Ok(Harvest {
        personalized,
        classic,
    })
}

fn personalized_builds() -> Result<Vec<(String, PathBuf)>> {
    Ok(std::fs::read_dir(dir()?.join("personalized"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
        .filter(|e| e.path().join("BuildManifest.plist").is_file())
        .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
        .collect())
}

/// Move what an older xtool kept in its cache: `classic/<release>/` folders
/// as they are, and `<build>/Restore/` folders through [`store_restore`], so
/// only what a mount reads is kept. The old folder goes once it is empty.
fn migrate(legacy: &Path, store: &Path) -> Result<()> {
    for entry in std::fs::read_dir(legacy)?.flatten() {
        let path = entry.path();
        if entry.file_name() == "classic" {
            for release in std::fs::read_dir(&path)?.flatten() {
                let dest = store.join("classic").join(release.file_name());
                if dest.exists() {
                    std::fs::remove_dir_all(release.path())?;
                    continue;
                }
                std::fs::create_dir_all(store.join("classic"))?;
                if std::fs::rename(release.path(), &dest).is_err() {
                    copy_dir(&release.path(), &dest)?;
                    std::fs::remove_dir_all(release.path())?;
                }
            }
            let _ = std::fs::remove_dir(&path);
        } else if path.join("Restore/BuildManifest.plist").is_file() {
            // Write the new copy through the store's own path without
            // re-entering the migration that [`dir`] runs.
            let files = read_restore(&path.join("Restore"))?;
            store_restore_into(store, files)?;
            std::fs::remove_dir_all(&path)?;
        }
    }
    let _ = std::fs::remove_dir(legacy);
    Ok(())
}

/// [`store_restore`] into a given store, for the migration.
fn store_restore_into(store: &Path, files: BTreeMap<String, Vec<u8>>) -> Result<()> {
    let manifest = files
        .get("BuildManifest.plist")
        .ok_or_else(|| Error::msg("the developer image has no BuildManifest.plist"))?;
    let build = Value::from_reader(std::io::Cursor::new(manifest))
        .ok()
        .and_then(|v| {
            v.as_dictionary()?
                .get("ProductBuildVersion")?
                .as_string()
                .map(str::to_owned)
        })
        .ok_or_else(|| Error::msg("the developer image manifest names no build"))?;
    let dest = store.join("personalized").join(&build);
    if dest.join("BuildManifest.plist").is_file() {
        return Ok(());
    }
    let mut keep = needed_files(manifest)?;
    keep.push("BuildManifest.plist".to_owned());
    for path in keep {
        if let Some(bytes) = files.get(&path) {
            let to = dest.join(&path);
            std::fs::create_dir_all(to.parent().expect("a joined path has a parent"))?;
            std::fs::write(to, bytes)?;
        }
    }
    Ok(())
}

fn copy_dir(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)?.flatten() {
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &to.join(entry.file_name()))?;
        } else {
            std::fs::copy(entry.path(), to.join(entry.file_name()))?;
        }
    }
    Ok(())
}

/// The path inside an app bundle: the archive's `Xcode.app/` prefix gone.
fn inside_app(name: &str) -> &str {
    let name = name.strip_prefix("./").unwrap_or(name);
    match name.split_once('/') {
        Some((first, rest)) if first.ends_with(".app") => rest,
        _ => name,
    }
}

/// The release folder and file name of a classic image's member.
fn classic_member(inside: &str) -> Option<(&str, &str)> {
    let rest = inside.strip_prefix(DEVICE_SUPPORT)?;
    let (release, file) = rest.split_once('/')?;
    CLASSIC_FILES.contains(&file).then_some((release, file))
}

/// A manifest path that stays inside the folder it is read from.
fn safe_relative(path: &str) -> bool {
    !path.is_empty()
        && Path::new(path)
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
}

/// `27A9275` as (27, A, 9275), for newest-first order.
fn build_key(build: &str) -> (u32, String, u32) {
    let digits = build
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>();
    let rest = &build[digits.len()..];
    let letters = rest
        .chars()
        .take_while(char::is_ascii_alphabetic)
        .collect::<String>();
    let tail = rest[letters.len()..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>();
    (
        digits.parse().unwrap_or(0),
        letters,
        tail.parse().unwrap_or(0),
    )
}

/// `6.1 (10B141)` as (6, 1), for release order.
fn release_key(release: &str) -> (u32, u32) {
    let version = release.split(' ').next().unwrap_or(release);
    let mut parts = version.split('.');
    (
        parts.next().and_then(|p| p.parse().ok()).unwrap_or(0),
        parts.next().and_then(|p| p.parse().ok()).unwrap_or(0),
    )
}

/// A manifest number: an integer, or a `0x` hex string as Apple writes them.
fn number(value: Option<&Value>) -> Option<u64> {
    let value = value?;
    value.as_unsigned_integer().or_else(|| {
        let text = value.as_string()?;
        match text.strip_prefix("0x") {
            Some(hex) => u64::from_str_radix(hex, 16).ok(),
            None => text.parse().ok(),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_members_are_recognised_by_their_place_in_xcode() {
        assert!(is_member(
            "Xcode.app/Contents/Resources/Packages/XcodeSystemResources.pkg"
        ));
        assert!(is_member(
            "Xcode.app/Contents/Developer/Platforms/iPhoneOS.platform/DeviceSupport/6.1 (10B141)/DeveloperDiskImage.dmg"
        ));
        assert!(!is_member(
            "Xcode.app/Contents/Developer/Platforms/iPhoneOS.platform/DeviceSupport/5.1/Symbols/x"
        ));
        assert!(!is_member(
            "Xcode.app/Contents/Resources/Packages/MobileDevice.pkg"
        ));
    }

    #[test]
    fn a_device_finds_the_classic_image_of_its_release() {
        let dir = tempfile::tempdir().unwrap();
        for release in ["5.0", "5.1", "6.1 (10B141)"] {
            std::fs::create_dir_all(dir.path().join(release)).unwrap();
            std::fs::write(dir.path().join(release).join(CLASSIC_FILES[0]), b"").unwrap();
        }
        let found = |v| classic_in(dir.path(), v).map(|p| p.parent().unwrap().to_owned());
        assert_eq!(
            found("5.1.1"),
            Some(dir.path().join("5.1")),
            "an iPad 1's 5.1.1"
        );
        assert_eq!(found("6.1.3"), Some(dir.path().join("6.1 (10B141)")));
        assert_eq!(found("7.0"), None);
    }

    #[test]
    fn a_mount_keeps_each_identitys_image_and_trust_cache_only() {
        let identity = |image: &str, cache: &str| {
            let entry = |path: &str| {
                Value::Dictionary(plist::Dictionary::from_iter([(
                    "Info".to_owned(),
                    Value::Dictionary(plist::Dictionary::from_iter([(
                        "Path".to_owned(),
                        Value::from(path),
                    )])),
                )]))
            };
            Value::Dictionary(plist::Dictionary::from_iter([(
                "Manifest".to_owned(),
                Value::Dictionary(plist::Dictionary::from_iter([
                    ("PersonalizedDMG".to_owned(), entry(image)),
                    ("LoadableTrustCache".to_owned(), entry(cache)),
                ])),
            )]))
        };
        let manifest = Value::Dictionary(plist::Dictionary::from_iter([(
            "BuildIdentities".to_owned(),
            Value::Array(vec![
                identity("a.dmg", "Firmware/a.dmg.trustcache"),
                identity("a.dmg", "Firmware/a.dmg.trustcache"),
                identity("../escape.dmg", "Firmware/b.trustcache"),
            ]),
        )]));
        let mut bytes = Vec::new();
        manifest.to_writer_xml(&mut bytes).unwrap();
        assert_eq!(
            needed_files(&bytes).unwrap(),
            [
                "a.dmg",
                "Firmware/a.dmg.trustcache",
                "Firmware/b.trustcache"
            ],
            "each file once, and none outside the folder"
        );
    }

    #[test]
    fn builds_and_releases_order_newest_first_and_oldest_first() {
        assert!(build_key("27A9275") > build_key("26B5050"));
        assert!(build_key("27B10") > build_key("27A9275"));
        assert!(release_key("6.1 (10B141)") > release_key("5.1"));
        assert_eq!(number(Some(&Value::from("0x8110"))), Some(0x8110));
    }
}
