//! Matching a provisioning profile to a local signing identity.
//!
//! Mach-O code signing (`LC_CODE_SIGNATURE` SuperBlob + CMS blob) is **not**
//! implemented here: [`sign_app`] returns [`crate::Error::Unsupported`] and the
//! CLI tells the caller to pass a pre-signed bundle. Everything upstream of that
//! — picking the profile, picking the certificate, deriving entitlements — is
//! implemented, so signing can be added in one place.

use std::path::Path;

use plist::{Dictionary, Value};

use crate::model::{Certificate, Mobileprovision};
use crate::paths;
use crate::plistx::DictExt;
use crate::{Error, Result};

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
    let Ok(root) = paths::identities_dir() else { return Vec::new() };
    let Ok(entries) = std::fs::read_dir(&root) else { return Vec::new() };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let cert_path = entry.path().join("cert.pem");
        let key_path = entry.path().join("key.pem");
        let Ok(cert) = Certificate::from_path(&cert_path) else { continue };
        let Ok(key_pem) = std::fs::read_to_string(&key_path) else { continue };
        let Some(team_id) = cert.team_id().map(str::to_owned) else { continue };
        out.push(Identity { team_id, certificate: cert, key_pem });
    }
    out
}

/// The identity to sign `bundle_id` for, given the profiles in hand.
pub struct Selection {
    pub profile: Mobileprovision,
    pub identity: Identity,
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
            if !profile.covers_device(udid) && !is_development(profile) {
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

fn is_development(profile: &Mobileprovision) -> bool {
    // Development profiles embed ProvisionedDevices; App Store ones do not.
    !profile.provisioned_devices().is_empty()
}

/// Entitlements to sign with: the profile's grants, plus the debugger
/// entitlement for debug builds.
pub fn entitlements_for(profile: &Mobileprovision, debug: bool) -> Dictionary {
    let mut entitlements = profile.entitlements();
    entitlements.insert(
        "get-task-allow".to_owned(),
        Value::from(debug),
    );
    entitlements
}

/// Sign a built `.app` bundle.
///
/// Not implemented: writing a Mach-O code signature requires building the
/// `LC_CODE_SIGNATURE` SuperBlob, the Code Resources directory hash and a CMS
/// detached signature, which is a subsystem of its own. Pass a bundle that is
/// already signed, or add signing here.
pub fn sign_app(_app_dir: &Path, _selection: &Selection, _debug: bool) -> Result<()> {
    Err(Error::Unsupported(
        "Mach-O code signing is not implemented; sign the .app with an external tool before installing",
    ))
}

/// True if `app_dir`'s Mach-O already carries a code signature load command.
///
/// Reads `LC_CODE_SIGNATURE` (0x20) out of the load commands; no full Mach-O
/// parser is needed for a yes/no answer.
pub fn is_signed(app_dir: &Path, executable: &str) -> Result<bool> {
    let path = app_dir.join(executable);
    let bytes = std::fs::read(&path)
        .map_err(|e| Error::msg(format!("cannot read {}: {e}", path.display())))?;
    check_signed(&bytes).ok_or_else(|| {
        Error::msg(format!(
            "{} is not a Mach-O binary (bad magic)",
            path.display()
        ))
    })
}

const LC_CODE_SIGNATURE: u32 = 0x20;

/// Scan a Mach-O image for a code signature load command.
pub fn check_signed(bytes: &[u8]) -> Option<bool> {
    let (is64, base) = MachBase::detect(bytes)?;
    // `ncmds` is at offset 16 in both mach_header and mach_header_64.
    let ncmds =
        u32::from_le_bytes(bytes.get(base + 16..base + 20)?.try_into().ok()?) as usize;
    let mut off = base + if is64 { 32 } else { 28 };
    for _ in 0..ncmds {
        let cmd = u32::from_le_bytes(bytes.get(off..off + 4)?.try_into().ok()?);
        let size = u32::from_le_bytes(bytes.get(off + 4..off + 8)?.try_into().ok()?) as usize;
        if size < 8 {
            return Some(false);
        }
        if cmd == LC_CODE_SIGNATURE {
            return Some(true);
        }
        off += size;
    }
    Some(false)
}

/// Where a Mach-O header starts, and whether it is 64-bit.
struct MachBase;

impl MachBase {
    /// `(is64, offset of the mach_header)`; fat images report their first slice.
    fn detect(bytes: &[u8]) -> Option<(bool, usize)> {
        let magic = u32::from_be_bytes(bytes.get(..4)?.try_into().ok()?);
        match magic {
            // MH_MAGIC_64 / MH_CIGAM_64
            0xfeedfacf | 0xcffaedfe => Some((true, 0)),
            // MH_MAGIC / MH_CIGAM
            0xfeedface | 0xcefaedfe => Some((false, 0)),
            // Fat binary: take the first architecture. `fat_arch` is 20 bytes
            // for 32-bit offsets and 32 for the 64-bit (…bf) variant.
            0xcafebabe | 0xbebafeca | 0xcafebabf | 0xbfebafec => {
                let nfat = u32::from_be_bytes(bytes.get(4..8)?.try_into().ok()?) as usize;
                let stride = if magic == 0xcafebabf || magic == 0xbfebafec {
                    32
                } else {
                    20
                };
                let arch = 8 + nfat.checked_mul(stride)?;
                let off =
                    u32::from_be_bytes(bytes.get(arch + 4..arch + 8)?.try_into().ok()?) as usize;
                let sub = u32::from_be_bytes(bytes.get(off..off + 4)?.try_into().ok()?).to_be();
                match sub {
                    0xfeedfacf => Some((true, off)),
                    0xfeedface => Some((false, off)),
                    _ => None,
                }
            }
            _ => None,
        }
    }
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
