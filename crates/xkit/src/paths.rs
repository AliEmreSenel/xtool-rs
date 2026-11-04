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

/// Base URL of an external anisette (Apple device attestation) server.
/// Unset — the default — xtool mints the headers itself with the built-in
/// provider; set it to delegate to a server (`anisette`, other anisette servers, …).
pub fn anisette_url() -> Option<String> {
    std::env::var("XTOOL_ANISETTE_URL").ok()
}

/// Where the built-in anisette provider keeps its provisioning (`adi.pb`).
pub fn anisette_dir() -> Result<PathBuf> {
    Ok(home()?.join("anisette"))
}

/// Where Apple's attestation natives are cached, one directory per ABI.
pub fn anisette_lib_dir() -> Result<PathBuf> {
    Ok(cache()?.join("anisette/lib").join(anisette_arch()?))
}

/// The directory name Apple's download uses for this machine's ABI.
pub fn anisette_arch() -> Result<&'static str> {
    match std::env::consts::ARCH {
        "x86_64" => Ok("x86_64"),
        "aarch64" => Ok("arm64-v8a"),
        "x86" => Ok("x86"),
        "arm" => Ok("armeabi-v7a"),
        other => Err(crate::Error::msg(format!(
            "Apple ships no attestation natives for {other}; set \
             $XTOOL_ANISETTE_URL to use an anisette server"
        ))),
    }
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
