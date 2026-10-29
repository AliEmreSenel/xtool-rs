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

/// Base URL of the anisette (Apple device attestation) server.
pub fn anisette_url() -> String {
    std::env::var("XTOOL_ANISETTE_URL").unwrap_or_else(|_| "http://127.0.0.1:6969".to_string())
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
    let tmp = path.with_extension("tmp");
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
