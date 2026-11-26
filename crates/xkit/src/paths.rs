use std::path::{Path, PathBuf};

use crate::Result;

/// State directory: `$XTOOL_HOME`, else `$XDG_CONFIG_HOME/xtool`, else `~/.config/xtool`.
///
/// Holds the auth token, signing identities and downloaded SDK references.
pub fn home() -> Result<PathBuf> {
    if let Some(p) = std::env::var_os("XTOOL_HOME") {
        return Ok(PathBuf::from(p));
    }
    let base = dirs::config_dir().ok_or_else(|| {
        crate::Error::msg("cannot find a config directory; set $XTOOL_HOME explicitly")
    })?;
    Ok(base.join("xtool"))
}

/// Cache directory for build artefacts, SDKs and profile downloads.
pub fn cache() -> Result<PathBuf> {
    if let Some(p) = std::env::var_os("XTOOL_CACHE") {
        return Ok(PathBuf::from(p));
    }
    let base = dirs::cache_dir().ok_or_else(|| {
        crate::Error::msg("cannot find a cache directory; set $XTOOL_CACHE explicitly")
    })?;
    Ok(base.join("xtool"))
}

/// What xtool keeps for the user that it cannot fetch again by itself: the
/// developer images taken from an Xcode, and the tools it builds.
/// `$XTOOL_HOME` when that is set, else `$XDG_DATA_HOME/xtool`.
pub fn data_dir() -> Result<PathBuf> {
    if let Some(p) = std::env::var_os("XTOOL_HOME") {
        return Ok(PathBuf::from(p));
    }
    let base = dirs::data_dir().ok_or_else(|| {
        crate::Error::msg("cannot find a data directory; set $XTOOL_HOME explicitly")
    })?;
    Ok(base.join("xtool"))
}

/// The user's downloads folder, where an Xcode archive usually lands.
pub fn downloads_dir() -> Option<PathBuf> {
    dirs::download_dir()
}

/// Tools xtool builds for the user, such as Apple's ld64.
pub fn tools_dir() -> Result<PathBuf> {
    Ok(data_dir()?.join("tools"))
}

pub fn auth_token_path() -> Result<PathBuf> {
    Ok(home()?.join("auth.json"))
}

/// Directory holding signing identities (`<team-id>/{cert.pem,key.pem}`).
pub fn identities_dir() -> Result<PathBuf> {
    Ok(home()?.join("identities"))
}

/// Where pairing records live. usbmuxd/lockdownd share `/var/lib/lockdown`;
/// override with `$XTOOL_LOCKDOWN_DIR` to run unprivileged against a mock.
pub fn lockdown_dir() -> PathBuf {
    std::env::var_os("XTOOL_LOCKDOWN_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/var/lib/lockdown"))
}

/// usbmuxd control socket. Arch/Fedora use `/var/run/usbmuxd`, the upstream
/// default socket path for the 1.1.x daemon.
pub fn usbmuxd_socket() -> PathBuf {
    std::env::var_os("XTOOL_USBMUXD_SOCKET")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/var/run/usbmuxd"))
}

/// Base URL of an external anisette (Apple device attestation) server.
/// Unset — the default — xtool mints the
/// headers through the local sandbox helper configured in
/// `$XTOOL_HOME/anisette.json` (see `docs/LOCAL_ANISETTE.md`).
pub fn anisette_url() -> Option<String> {
    std::env::var("XTOOL_ANISETTE_URL").ok()
}

/// The local sandbox helper: the pins are the review boundary; see
/// `docs/LOCAL_ANISETTE.md` for the review and the build.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalAnisette {
    /// The reviewed ADI server executable.
    pub server: PathBuf,
    /// Its SHA-256 as lower-case hex: xtool refuses a binary that differs.
    pub server_sha256: String,
    /// The Apple-signed `adid` binary the server drives.
    pub binary: PathBuf,
    /// Private (0700) directory holding the provisioned `identity.json`.
    pub state_dir: PathBuf,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct AnisetteConfig {
    command: Option<Vec<String>>,
    local: Option<LocalAnisette>,
}

/// The saved `$XTOOL_HOME/anisette.json`; absent is `None`.
fn anisette_config() -> Result<Option<AnisetteConfig>> {
    let path = home()?.join("anisette.json");
    match std::fs::read(&path) {
        Ok(bytes) => Ok(Some(
            serde_json::from_slice::<AnisetteConfig>(&bytes)
                .map_err(|e| crate::Error::msg(format!("{}: {e}", path.display())))?,
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// A custom header provider, invoked directly without a shell or inherited
/// environment. Persist its argv in `$XTOOL_HOME/anisette.json` as `command`,
/// or name one absolute executable in `$XTOOL_ANISETTE_COMMAND`.
pub fn anisette_command() -> Result<Option<Vec<String>>> {
    let command = if let Some(program) = std::env::var_os("XTOOL_ANISETTE_COMMAND") {
        vec![program.to_string_lossy().into_owned()]
    } else {
        match anisette_config()?.and_then(|c| c.command) {
            Some(command) => command,
            None => return Ok(None),
        }
    };
    if command.is_empty() || !Path::new(&command[0]).is_absolute() {
        return Err(crate::Error::msg(
            "anisette command must name an absolute executable path",
        ));
    }
    Ok(Some(command))
}

/// The local sandbox helper, when `$XTOOL_HOME/anisette.json` carries a
/// `local` block.
pub fn anisette_local() -> Result<Option<LocalAnisette>> {
    let Some(local) = anisette_config()?.and_then(|c| c.local) else {
        return Ok(None);
    };
    if local.server_sha256.len() != 64
        || !local
            .server_sha256
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return Err(crate::Error::msg(
            "anisette server_sha256 must be 64 lower-case hex digits",
        ));
    }
    for (what, path) in [
        ("server", &local.server),
        ("binary", &local.binary),
        ("state_dir", &local.state_dir),
    ] {
        if !path.is_absolute() {
            return Err(crate::Error::msg(format!(
                "anisette {what} must name an absolute path"
            )));
        }
    }
    Ok(Some(local))
}

/// Where downloaded Swift SDKs (Darwin/iOS) are unpacked for toolset use.
pub fn sdk_dir() -> Result<PathBuf> {
    Ok(cache()?.join("sdks"))
}

pub fn ensure_dir(path: &Path) -> Result<PathBuf> {
    std::fs::create_dir_all(path)?;
    Ok(path.to_path_buf())
}

/// Write `bytes` to `path` atomically (temp file in the same directory + rename).
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // A shared temp name lets two processes rename each other's half-written
    // buffer into place; a per-process name keeps them independent.
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Like [`write_atomic`], for files that hold secrets (tokens, private keys).
pub fn write_atomic_private(path: &Path, bytes: &[u8]) -> Result<()> {
    write_atomic(path, bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// The name `dir` carries for `name`, read the way macOS's case-insensitive
/// filesystem reads it: `name` itself when it exists, else the entry that
/// matches it without regard to case - the first in order when the
/// directory carries several. `None` when no spelling answers.
pub fn name_on_disk(dir: &Path, name: &str) -> Option<String> {
    if dir.join(name).symlink_metadata().is_ok() {
        return Some(name.to_owned());
    }
    let wanted = name.to_lowercase();
    let mut found: Vec<String> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|entry| entry.to_lowercase() == wanted)
        .collect();
    found.sort();
    found.into_iter().next()
}

/// `path` spelled the way the filesystem carries it. A project written on
/// macOS names its files in whatever case its author typed, and the Mac
/// answers every spelling; Linux answers only the one on disk. Each
/// component is looked up in turn, and the walk ends at the first that no
/// spelling answers - a file a build is still to create - with the rest of
/// the path as written.
pub fn on_disk(path: &Path) -> PathBuf {
    if path.symlink_metadata().is_ok() {
        return path.to_path_buf();
    }
    let mut out = PathBuf::new();
    let mut components = path.components();
    for part in components.by_ref() {
        let std::path::Component::Normal(name) = part else {
            out.push(part.as_os_str());
            continue;
        };
        let Some(name) = name.to_str() else {
            out.push(name);
            break;
        };
        match name_on_disk(&out, name) {
            Some(found) => out.push(found),
            None => {
                out.push(name);
                break;
            }
        }
    }
    out.extend(components);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_takes_the_case_the_filesystem_carries() {
        let root = tempfile::tempdir().unwrap();
        let base = root.path();
        std::fs::create_dir_all(base.join("Sources/App")).unwrap();
        std::fs::write(base.join("Sources/App/Main.swift"), "").unwrap();
        assert_eq!(
            on_disk(&base.join("sources/app/main.swift")),
            base.join("Sources/App/Main.swift")
        );
        // A file still to be created keeps its spelling past the folders
        // that exist.
        assert_eq!(
            on_disk(&base.join("sources/Out/new.swift")),
            base.join("Sources/Out/new.swift")
        );
        assert_eq!(
            on_disk(&base.join("Sources/App/Main.swift")),
            base.join("Sources/App/Main.swift")
        );
    }
}
