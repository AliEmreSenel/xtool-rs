//! Signing a built bundle: pick a provisioning profile and the identity it
//! authorises, then write a real Mach-O code signature into every binary the
//! bundle contains.
//!
//! The Mach-O work itself lives in [`crate::macho`]; this module decides what
//! each binary is signed *as*. The order inside [`sign_app`] is load-bearing: a
//! signature hashes the bundle's contents, so nested code is signed first, the
//! app's own executable next, and `embedded.mobileprovision` plus the
//! `<Name>.entitlements` file last — they describe a signature that has to
//! exist already.

use std::path::Path;

use plist::{Dictionary, Value};

use crate::model::{Certificate, Mobileprovision};
use crate::paths;
use crate::plistx::DictExt;
use crate::{macho, Error, Result};

/// A local signing identity: the certificate plus its private key.
pub struct Identity {
    pub team_id: String,
    pub certificate: Certificate,
    pub key_pem: String,
}

/// Save a certificate/key pair as `<identities>/<team-id>/{cert.pem,key.pem}`.
pub fn save_identity(team_id: &str, cert_pem: &str, key_pem: &str) -> Result<std::path::PathBuf> {
    let dir = paths::ensure_dir(&paths::identities_dir()?.join(team_id))?;
    std::fs::write(dir.join("cert.pem"), cert_pem)?;
    paths::write_atomic_private(&dir.join("key.pem"), key_pem.as_bytes())?;
    Ok(dir)
}

/// Every identity stored under `$XTOOL_HOME/identities`.
pub fn load_identities() -> Vec<Identity> {
    let Ok(root) = paths::identities_dir() else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let cert_path = entry.path().join("cert.pem");
        let key_path = entry.path().join("key.pem");
        let Ok(cert) = Certificate::from_path(&cert_path) else {
            continue;
        };
        let Ok(key_pem) = std::fs::read_to_string(&key_path) else {
            continue;
        };
        let Some(team_id) = cert.team_id().map(str::to_owned) else {
            continue;
        };
        out.push(Identity {
            team_id,
            certificate: cert,
            key_pem,
        });
    }
    out
}

/// The identity to sign `bundle_id` for, given the profiles in hand.
pub struct Selection {
    pub profile: Mobileprovision,
    pub identity: Identity,
}

/// Reuse valid profiles for a freshly rebuilt bundle tree, including App IDs
/// previously assigned by xtool. Plan every selection before changing files.
pub fn select_bundle_tree(
    app_dir: &Path,
    identity_id: &str,
    udid: Option<&str>,
    profiles: &[Mobileprovision],
    identities: &[Identity],
) -> Result<Selection> {
    fn plan(
        dir: &Path,
        identity_id: &str,
        udid: Option<&str>,
        profiles: &[Mobileprovision],
        identities: &[Identity],
        planned: &mut Vec<(std::path::PathBuf, String, Selection)>,
    ) -> Result<()> {
        let original = bundle_id_of(dir)?;
        let issued =
            crate::provision::identifier(&crate::provision::sanitize(&original), identity_id);
        let (id, selection) = match select(&original, udid, profiles, identities) {
            Ok(selection) => (original, selection),
            Err(_) => (issued.clone(), select(&issued, udid, profiles, identities)?),
        };
        // A profile cached before the bundle asked for an app group would sign
        // it without one, and the app would find no shared container. Only
        // provisioning can register the group, so do not reuse such a profile.
        if let Some(missing) = ungranted_group(dir, &selection.profile)? {
            return Err(Error::NoIdentity(format!(
                "the profile for {id} does not grant app group `{missing}`"
            )));
        }
        planned.push((dir.to_owned(), id, selection));
        for subdir in CODE_DIRS {
            let path = dir.join(subdir);
            if !path.is_dir() {
                continue;
            }
            for entry in std::fs::read_dir(path)? {
                let path = entry?.path();
                if path.is_dir()
                    && BUNDLE_SUFFIXES
                        .iter()
                        .any(|suffix| path.to_string_lossy().ends_with(suffix))
                {
                    plan(&path, identity_id, udid, profiles, identities, planned)?;
                }
            }
        }
        Ok(())
    }
    let mut planned = Vec::new();
    plan(
        app_dir,
        identity_id,
        udid,
        profiles,
        identities,
        &mut planned,
    )?;
    for (dir, id, selection) in &planned {
        let mut info = Value::from_file(dir.join("Info.plist"))?;
        crate::provision::rename_bundle(
            info.as_dictionary_mut()
                .ok_or_else(|| Error::msg("bundle Info.plist is not a dictionary"))?,
            id,
        );
        info.to_file_xml(dir.join("Info.plist"))?;
        std::fs::write(
            dir.join("embedded.mobileprovision"),
            selection.profile.der(),
        )?;
    }
    Ok(planned.remove(0).2)
}

/// Pick the profile that covers `udid` and `bundle_id`, and the identity whose
/// certificate that profile authorises.
pub fn select(
    bundle_id: &str,
    udid: Option<&str>,
    profiles: &[Mobileprovision],
    identities: &[Identity],
) -> Result<Selection> {
    if profiles.is_empty() {
        return Err(Error::NoIdentity(format!(
            "no provisioning profiles for {bundle_id}; run `xtool ds profiles --bundle-id {bundle_id}`"
        )));
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or_default();

    for profile in profiles.iter().filter(|p| !p.is_expired(now)) {
        if !profile.name_matches_bundle(bundle_id) {
            continue;
        }
        if let Some(udid) = udid {
            if !profile.covers_device(udid) {
                continue;
            }
        }
        for identity in identities {
            if profile
                .matches_certificate(&identity.certificate)
                .unwrap_or(false)
            {
                return Ok(Selection {
                    profile: Mobileprovision::from_der(profile.der())?,
                    identity: Identity {
                        team_id: identity.team_id.clone(),
                        certificate: identity.certificate.clone(),
                        key_pem: identity.key_pem.clone(),
                    },
                });
            }
        }
    }

    let cert_hint = if identities.is_empty() {
        "no signing identities found; run `xtool auth --create-identity`"
    } else {
        "no identity matches the profile's DeveloperCertificates"
    };
    Err(Error::NoIdentity(format!(
        "no profile+identity pair for {bundle_id}: {cert_hint}"
    )))
}

/// The grants a binary is signed with: the profile's entitlements, retargeted
/// at one bundle ID and adjusted for debugging.
///
/// iOS only accepts an `application-identifier` of `<team>.<bundle-id>`, so a
/// profile that authorises wildcards has to be made concrete, and every nested
/// bundle (an app extension, a watch app) is signed under *its own* ID.
pub fn entitlements_for_bundle(
    profile: &Mobileprovision,
    bundle_id: &str,
    team_id: &str,
    debug: bool,
) -> Dictionary {
    retarget(profile.entitlements(), bundle_id, team_id, debug)
}

/// Point the App ID, team and keychain group at one bundle, and set
/// `get-task-allow` to match the configuration. Shared by the profile-derived
/// and file-based entitlements.
fn retarget(
    mut entitlements: Dictionary,
    bundle_id: &str,
    team_id: &str,
    debug: bool,
) -> Dictionary {
    entitlements.insert(
        "application-identifier".to_owned(),
        Value::from(format!("{team_id}.{bundle_id}")),
    );
    entitlements.insert(
        "com.apple.developer.team-identifier".to_owned(),
        Value::from(team_id),
    );
    // Keychain access follows the App ID: the group named after the bundle is
    // the one a development profile authorises. Anything the file declared for
    // another App ID is replaced, as upstream's `update(teamID:bundleID:)` does.
    entitlements.insert(
        "keychain-access-groups".to_owned(),
        Value::Array(vec![Value::from(format!("{team_id}.{bundle_id}"))]),
    );
    // Development signing has to let the debugger attach; distribution must not.
    entitlements.insert("get-task-allow".to_owned(), Value::from(debug));
    entitlements
}

/// The entitlements a bundle declares in its `<Executable>.entitlements` file,
/// when it has one. This is what provisioning asks the portal to authorise —
/// the counterpart of reading the entitlements off a built binary.
pub fn declared_entitlements(dir: &Path) -> Result<Option<Dictionary>> {
    entitlements_file(dir, &executable_of(dir)?)
}

/// Write a bundle's declared entitlements, so signing carries the exact set
/// provisioning settled on.
pub fn write_entitlements(dir: &Path, executable: &str, entitlements: &Dictionary) -> Result<()> {
    let xml = crate::plistx::encode_xml(&Value::Dictionary(entitlements.clone()))?;
    let path = dir.join(format!("{executable}.entitlements"));
    std::fs::write(&path, xml)
        .map_err(|e| Error::msg(format!("cannot write {}: {e}", path.display())))
}

/// An `<Executable>.entitlements` file, when the bundle has one.
fn entitlements_file(dir: &Path, executable: &str) -> Result<Option<Dictionary>> {
    let path = dir.join(format!("{executable}.entitlements"));
    if !path.is_file() {
        return Ok(None);
    }
    let value = plist::Value::from_file(&path)
        .map_err(|e| Error::msg(format!("cannot read {}: {e}", path.display())))?;
    let dict = value
        .as_dictionary()
        .ok_or_else(|| Error::msg(format!("{} is not a plist dictionary", path.display())))?;
    Ok(Some(dict.clone()))
}

/// Entitlements for one bundle on disk: an `<Executable>.entitlements` file
/// inside it wins -- that is what the manifest's `entitlementsPath` becomes once
/// assembly copies it in, and it carries the capability grants an app asks for,
/// which a profile alone cannot know. Everything else falls back to the profile.
fn bundle_entitlements(
    dir: &Path,
    recipe: &Recipe,
    bundle_id: &str,
    executable: &str,
) -> Result<Vec<u8>> {
    if let Some(dict) = entitlements_file(dir, executable)? {
        let dict = retarget(dict, bundle_id, recipe.team, recipe.debug);
        let profile = bundle_profile(dir, recipe.profile);
        let dict = granted(dict, &profile.entitlements(), bundle_id);
        return crate::plistx::encode_xml(&Value::Dictionary(dict));
    }
    // No file: the profile issued for this bundle carries its grants. Signing
    // writes one per bundle, so an extension is signed under its own ID.
    recipe.entitlements(dir, bundle_id)
}

/// The entitlements of `wanted` the profile grants. iOS installs nothing
/// whose signature asks for an entitlement its profile leaves out, and a
/// file may name one no capability registers - iSH's
/// `com.apple.developer.user-fonts` - or one a free team cannot have; that
/// one is dropped, and said so, rather than failing the install.
///
/// An app group is granted under the id provisioning issued it -
/// `group.app.ish.iSH` as `group.XTL-<team>.app.ish.iSH` - so a group the
/// file names is signed as the issued group it stands for.
fn granted(mut wanted: Dictionary, profile: &Dictionary, bundle_id: &str) -> Dictionary {
    wanted.retain(|key, _| {
        let grants = profile.contains_key(key);
        if !grants {
            tracing::warn!(
                "{bundle_id}: signed without `{key}`, which its provisioning profile does not grant"
            );
        }
        grants
    });
    let issued = string_array(profile.get(crate::provision::APP_GROUPS));
    if let Some(Value::Array(groups)) = wanted.get_mut(crate::provision::APP_GROUPS) {
        groups.retain_mut(|group| {
            let Some(id) = group.as_string().map(str::to_owned) else {
                return false;
            };
            match issued_group(&issued, &id) {
                Some(granted) => {
                    *group = Value::from(granted);
                    true
                }
                None => {
                    tracing::warn!(
                        "{bundle_id}: signed without app group `{id}`, which its provisioning profile does not grant"
                    );
                    false
                }
            }
        });
    }
    wanted
}

/// An app group the bundle's entitlements file asks for that `profile` does
/// not grant, under its own id or the one provisioning issued for it.
fn ungranted_group(dir: &Path, profile: &Mobileprovision) -> Result<Option<String>> {
    let Some(wanted) = declared_entitlements(dir)? else {
        return Ok(None);
    };
    let entitlements = profile.entitlements();
    let issued = string_array(entitlements.get(crate::provision::APP_GROUPS));
    Ok(string_array(wanted.get(crate::provision::APP_GROUPS))
        .into_iter()
        .find(|id| issued_group(&issued, id).is_none())
        .map(str::to_owned))
}

/// The group of `issued` that `id` stands for: itself, or the group
/// provisioning registered for it under the account's prefix.
fn issued_group<'a>(issued: &[&'a str], id: &str) -> Option<&'a str> {
    if let Some(same) = issued.iter().find(|group| **group == id) {
        return Some(same);
    }
    let sanitized = crate::provision::sanitize_group(id);
    issued
        .iter()
        .find(|group| crate::provision::sanitize_group(group) == sanitized)
        .copied()
}

fn string_array(value: Option<&Value>) -> Vec<&str> {
    value
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_string).collect())
        .unwrap_or_default()
}

/// Point the group ids a bundle's Info.plist names - a File Provider's
/// `NSExtensionFileProviderDocumentGroup` - at the groups its signature
/// carries: the extension finds its files in the group the app was issued,
/// not in the one the project named.
fn retarget_info_groups(dir: &Path, entitlements: &[u8]) -> Result<()> {
    let signed = plist::Value::from_reader_xml(entitlements)
        .ok()
        .and_then(Value::into_dictionary)
        .unwrap_or_default();
    let groups = string_array(signed.get(crate::provision::APP_GROUPS));
    if groups.is_empty() {
        return Ok(());
    }
    fn walk(value: &mut Value, groups: &[&str]) -> bool {
        match value {
            Value::String(text) if text.starts_with(crate::provision::GROUP_PREFIX) => {
                match issued_group(groups, text) {
                    Some(group) if group != text => {
                        *text = group.to_owned();
                        true
                    }
                    _ => false,
                }
            }
            Value::Array(items) => items
                .iter_mut()
                .fold(false, |changed, item| walk(item, groups) | changed),
            Value::Dictionary(dict) => dict
                .iter_mut()
                .fold(false, |changed, (_, item)| walk(item, groups) | changed),
            _ => false,
        }
    }
    let path = dir.join("Info.plist");
    let mut info = Value::from_file(&path)?;
    if walk(&mut info, &groups) {
        info.to_file_xml(&path)?;
    }
    Ok(())
}

/// Sign a built `.app` bundle in place: nested code, then the app's executable,
/// then the profile and the entitlements file that describe the signature.
pub fn sign_app(app_dir: &Path, selection: &Selection, debug: bool) -> Result<()> {
    let recipe = Recipe {
        team: &selection.identity.team_id,
        der: selection.identity.certificate.der(),
        key_pem: &selection.identity.key_pem,
        profile: &selection.profile,
        debug,
    };
    std::fs::write(
        app_dir.join("embedded.mobileprovision"),
        recipe.profile.der(),
    )
    .map_err(|e| Error::msg(format!("cannot write embedded.mobileprovision: {e}")))?;
    // The profile is a sealed resource and must be present before signing.
    sign_bundle(app_dir, &recipe)?;
    // The file records what the signature carries, so it is written from the
    // entitlements that were actually used, not recomputed from the profile.
    let name = executable_of(app_dir)?;
    let xml = bundle_entitlements(app_dir, &recipe, &bundle_id_of(app_dir)?, &name)?;
    std::fs::write(app_dir.join(format!("{name}.entitlements")), xml)?;
    Ok(())
}

/// Subdirectories that hold code, in the layout iOS expects.
const CODE_DIRS: [&str; 6] = [
    "PlugIns",
    "Extensions",
    "Watch",
    "XPCServices",
    "AppClips",
    "Frameworks",
];
/// Directory suffixes that are bundles with their own Info.plist.
const BUNDLE_SUFFIXES: [&str; 4] = [".appex", ".app", ".appclip", ".xpc"];

/// Everything one signing run needs, shared by all binaries in the tree.
struct Recipe<'a> {
    team: &'a str,
    der: &'a [u8],
    key_pem: &'a str,
    profile: &'a Mobileprovision,
    debug: bool,
}

impl Recipe<'_> {
    fn entitlements(&self, dir: &Path, bundle_id: &str) -> Result<Vec<u8>> {
        let profile = bundle_profile(dir, self.profile);
        let dict = entitlements_for_bundle(&profile, bundle_id, self.team, self.debug);
        crate::plistx::encode_xml(&Value::Dictionary(dict))
    }

    fn sign(&self, path: &Path, identifier: &str, entitlements: Option<&[u8]>) -> Result<()> {
        self.sign_sealed(path, identifier, entitlements, None, None)
    }

    fn sign_sealed(
        &self,
        path: &Path,
        identifier: &str,
        entitlements: Option<&[u8]>,
        info_plist: Option<&[u8]>,
        resources: Option<&[u8]>,
    ) -> Result<()> {
        let signing = macho::Signing {
            identifier,
            team_id: (!self.team.is_empty()).then_some(self.team),
            entitlements,
            identity: Some((self.der, self.key_pem)),
            page_size: 0,
            info_plist,
            resources,
        };
        macho::sign_file(path, &signing).map_err(|e| {
            Error::msg(format!(
                "cannot sign {identifier} ({}): {e}",
                path.display()
            ))
        })
    }
}

/// The profile a bundle carries, when it parses; the caller's otherwise.
fn bundle_profile<'a>(
    dir: &Path,
    fallback: &'a Mobileprovision,
) -> std::borrow::Cow<'a, Mobileprovision> {
    std::fs::read(dir.join("embedded.mobileprovision"))
        .ok()
        .and_then(|bytes| Mobileprovision::from_der(&bytes).ok())
        .map_or(
            std::borrow::Cow::Borrowed(fallback),
            std::borrow::Cow::Owned,
        )
}

fn sign_bundle(dir: &Path, recipe: &Recipe) -> Result<()> {
    let bundle_id = bundle_id_of(dir)?;
    let executable = executable_of(dir)?;
    let xml = bundle_entitlements(dir, recipe, &bundle_id, &executable)?;
    std::fs::write(dir.join(format!("{executable}.entitlements")), &xml)?;
    retarget_info_groups(dir, &xml)?;
    sign_nested(dir, &bundle_id, recipe, None)?;
    let resources = seal_resources(dir, &executable)?;
    let info = std::fs::read(dir.join("Info.plist"))?;
    recipe.sign_sealed(
        &dir.join(&executable),
        &bundle_id,
        Some(&xml),
        Some(&info),
        Some(&resources),
    )
}

/// Apple's v1/v2 resource envelope. Executables and Info.plist are sealed by
/// the CodeDirectory; the envelope covers the remaining files and symlinks.
fn seal_resources(dir: &Path, executable: &str) -> Result<Vec<u8>> {
    use openssl::hash::{hash, MessageDigest};
    use sha2::{Digest, Sha256};
    fn walk(
        root: &Path,
        path: &Path,
        executable: &str,
        files: &mut Dictionary,
        files2: &mut Dictionary,
    ) -> Result<()> {
        let mut entries = std::fs::read_dir(path)?.collect::<std::io::Result<Vec<_>>>()?;
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            let name = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            if name == "_CodeSignature"
                || name == "Info.plist"
                || name == executable
                || name == "PkgInfo"
                || name == "CodeResources"
            {
                continue;
            }
            let kind = entry.file_type()?;
            if kind.is_symlink() {
                let target = std::fs::read_link(&path)?;
                files2.insert(
                    name,
                    crate::plistx::dict_with(|d| {
                        d.insert(
                            "symlink".into(),
                            Value::from(target.to_string_lossy().as_ref()),
                        );
                    }),
                );
            } else if kind.is_dir() {
                walk(root, &path, executable, files, files2)?;
            } else if kind.is_file() {
                let bytes = std::fs::read(&path)?;
                files.insert(
                    name.clone(),
                    Value::Data(hash(MessageDigest::sha1(), &bytes)?.to_vec()),
                );
                files2.insert(
                    name,
                    crate::plistx::dict_with(|d| {
                        d.insert("hash2".into(), Value::Data(Sha256::digest(&bytes).to_vec()));
                    }),
                );
            }
        }
        Ok(())
    }
    let mut files = Dictionary::new();
    let mut files2 = Dictionary::new();
    walk(dir, dir, executable, &mut files, &mut files2)?;
    let envelope = crate::plistx::dict_with(|d| {
        d.insert("files".into(), Value::Dictionary(files));
        d.insert("files2".into(), Value::Dictionary(files2));
        d.insert(
            "rules".into(),
            crate::plistx::dict_with(|r| {
                r.insert("^.*".into(), Value::Boolean(true));
            }),
        );
        d.insert(
            "rules2".into(),
            crate::plistx::dict_with(|r| {
                r.insert("^.*".into(), Value::Boolean(true));
                for pattern in [
                    "^Info\\.plist$",
                    "^PkgInfo$",
                    "^CodeResources$",
                    "^_CodeSignature/",
                ] {
                    r.insert(
                        pattern.into(),
                        crate::plistx::dict_with(|p| {
                            p.insert("omit".into(), Value::Boolean(true));
                            p.insert("weight".into(), Value::from(100));
                        }),
                    );
                }
            }),
        );
    });
    let bytes = crate::plistx::encode_xml(&envelope)?;
    std::fs::create_dir_all(dir.join("_CodeSignature"))?;
    std::fs::write(dir.join("_CodeSignature/CodeResources"), &bytes)?;
    Ok(bytes)
}

/// Sign the code a bundle contains before the bundle's own binary is hashed.
fn sign_nested(
    dir: &Path,
    bundle_id: &str,
    recipe: &Recipe,
    entitlements: Option<&[u8]>,
) -> Result<()> {
    for subdir in CODE_DIRS {
        let Ok(entries) = std::fs::read_dir(dir.join(subdir)) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if path.is_dir() && name.ends_with(".framework") {
                sign_framework(&path, bundle_id, recipe, entitlements)?;
            } else if path.is_dir() && BUNDLE_SUFFIXES.iter().any(|s| name.ends_with(s)) {
                sign_bundle(&path, recipe)?;
            } else if path.is_file() {
                sign_dylib(&path, bundle_id, recipe, entitlements)?;
            }
        }
    }
    Ok(())
}

/// A framework is a bundle: sign what it nests, then its own executable.
fn sign_framework(
    dir: &Path,
    container: &str,
    recipe: &Recipe,
    entitlements: Option<&[u8]>,
) -> Result<()> {
    let stem = dir
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_owned();
    sign_nested(dir, container, recipe, entitlements)?;
    let identifier = framework_id(dir, container, &stem);
    let executable = executable_of(dir).unwrap_or_else(|_| stem.clone());
    let resources = seal_resources(dir, &executable)?;
    let info = std::fs::read(dir.join("Info.plist"))?;
    recipe.sign_sealed(
        &dir.join(&executable),
        &identifier,
        entitlements,
        Some(&info),
        Some(&resources),
    )
}

/// A framework signs as its own bundle ID when it declares one. The dylibs
/// SwiftPM emits do not, and Xcode signs those as a path inside the container.
fn framework_id(dir: &Path, container: &str, stem: &str) -> String {
    match bundle_id_of(dir) {
        Ok(id) if !id.is_empty() && id != stem => id,
        _ => format!("{container}/Frameworks/{stem}"),
    }
}

/// A loose Mach-O in `Frameworks`: a dylib, a Swift runtime library. Xcode
/// signs these as `<bundle-id>/Frameworks/<name>` with the container's
/// entitlements, which is what a device expects.
fn sign_dylib(
    path: &Path,
    container: &str,
    recipe: &Recipe,
    entitlements: Option<&[u8]>,
) -> Result<()> {
    let Ok(bytes) = std::fs::read(path) else {
        return Ok(());
    };
    if !macho::is_macho(&bytes) {
        return Ok(()); // resources, plists, bundles of files
    }
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    recipe.sign(
        path,
        &format!("{container}/Frameworks/{name}"),
        entitlements,
    )
}

/// Whether a bundle carries an identity signature. A
/// linker's ad-hoc LC_CODE_SIGNATURE alone cannot authorize installation.
pub fn is_signed(app_dir: &Path, executable: &str) -> Result<bool> {
    let path = app_dir.join(executable);
    let bytes = std::fs::read(&path)
        .map_err(|e| Error::msg(format!("cannot read {}: {e}", path.display())))?;
    let signed = check_signed(&bytes).ok_or_else(|| {
        Error::msg(format!(
            "{} is not a Mach-O binary (bad magic)",
            path.display()
        ))
    })?;
    Ok(signed
        && macho::signature_of(&bytes)
            .and_then(macho::blobs)
            .is_some_and(|blobs| {
                blobs
                    .iter()
                    .any(|(slot, blob)| *slot == 0x10000 && blob.len() > 8)
            }))
}

/// Scan a Mach-O image for a code signature load command; `None` when the bytes
/// are not a Mach-O at all.
pub fn check_signed(bytes: &[u8]) -> Option<bool> {
    macho::check_signed(bytes)
}

/// Bundle ID from a built bundle's Info.plist.
pub fn bundle_id_of(app_dir: &Path) -> Result<String> {
    let plist = plist::Value::from_file(app_dir.join("Info.plist"))?;
    plist
        .as_dictionary()
        .and_then(|d| d.str("CFBundleIdentifier"))
        .map(str::to_owned)
        .ok_or_else(|| Error::msg("Info.plist has no CFBundleIdentifier"))
}

/// Executable name from a built bundle's Info.plist.
pub fn executable_of(app_dir: &Path) -> Result<String> {
    let plist = plist::Value::from_file(app_dir.join("Info.plist"))?;
    plist
        .as_dictionary()
        .and_then(|d| d.str("CFBundleExecutable"))
        .map(str::to_owned)
        .ok_or_else(|| Error::msg("Info.plist has no CFBundleExecutable"))
}
