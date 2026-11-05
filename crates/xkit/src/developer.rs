//! Per-user developer-directory selection for Xcode-compatible commands.

use std::path::{Path, PathBuf};

use crate::{paths, sdk, Error, Result};

const USAGE: &str =
    "Usage: xcode-select [-p|--print-path] [-s|--switch <path>] [-r|--reset] [-v|--version]\n\
Select an Xcode.app, Darwin SDK bundle, or Developer directory for xtool.\n\
DEVELOPER_DIR overrides the saved per-user selection.\n";

pub fn normalize(path: &Path) -> Result<PathBuf> {
    let path = [path.join("Contents/Developer"), path.join("Developer")]
        .into_iter()
        .find(|p| p.is_dir())
        .unwrap_or_else(|| path.to_path_buf());
    if !path.join("Platforms").is_dir() && !path.join("SDKs").is_dir() {
        return Err(Error::msg(format!(
            "xcode-select: invalid developer directory: {}",
            path.display()
        )));
    }
    std::fs::canonicalize(&path).map_err(|e| Error::msg(format!("{}: {e}", path.display())))
}

fn selection_file() -> Result<PathBuf> {
    Ok(paths::home()?.join("developer-directory.json"))
}

/// An explicit choice; absence leaves the installed Swift SDK's paths intact.
pub fn selected_dir() -> Result<Option<PathBuf>> {
    if let Some(path) = std::env::var_os("DEVELOPER_DIR").filter(|s| !s.is_empty()) {
        return normalize(Path::new(&path)).map(Some);
    }
    let file = selection_file()?;
    match std::fs::read(&file) {
        Ok(data) => {
            let path: PathBuf = serde_json::from_slice(&data)
                .map_err(|e| Error::msg(format!("{}: {e}", file.display())))?;
            normalize(&path).map(Some)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub fn for_bundle(bundle: &Path) -> Result<PathBuf> {
    Ok(selected_dir()?.unwrap_or_else(|| bundle.join("Developer")))
}

pub fn active_dir() -> Result<PathBuf> {
    if let Some(path) = selected_dir()? {
        return Ok(path);
    }
    let sdk = sdk::DarwinSDK::current()?.ok_or_else(|| Error::msg(
        "xcode-select: no active developer directory; install a Darwin SDK with `xtool sdk install <Xcode.xip>` or use --switch <path>"
    ))?;
    normalize(&sdk.bundle)
}

pub fn run(args: &[String]) -> Result<String> {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["-h" | "--help"] => Ok(USAGE.into()),
        ["-v" | "--version"] => Ok(format!(
            "xcode-select version xtool-{}.\n",
            env!("CARGO_PKG_VERSION")
        )),
        ["-p" | "--print-path"] => Ok(format!("{}\n", active_dir()?.display())),
        ["-s" | "--switch", path] => switch(Path::new(path)),
        [arg] if arg.starts_with("--switch=") => switch(Path::new(&arg[9..])),
        ["-r" | "--reset"] => {
            match std::fs::remove_file(selection_file()?) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            Ok(String::new())
        }
        ["--install"] => Err(Error::msg(
            "xcode-select: install the cross-platform tools with `xtool sdk install <Xcode.xip>`",
        )),
        _ => Err(Error::msg(format!(
            "xcode-select: invalid arguments\n{USAGE}"
        ))),
    }
}

fn switch(path: &Path) -> Result<String> {
    let selected = normalize(path)?;
    let file = selection_file()?;
    paths::write_atomic(&file, &serde_json::to_vec(&selected)?)?;
    Ok(String::new())
}

/// Resolve a platform SDK within a selected Xcode or Command Line Tools tree.
pub fn sdk_path(developer: &Path, platform: sdk::Platform) -> Result<PathBuf> {
    let prefix = platform.platform_dir();
    let dir = if developer.join("Platforms").is_dir() {
        developer.join(format!("Platforms/{prefix}.platform/Developer/SDKs"))
    } else {
        developer.join("SDKs")
    };
    let alias = dir.join(format!("{prefix}.sdk"));
    if alias.is_dir() {
        return Ok(std::fs::canonicalize(alias)?);
    }
    let mut versions = Vec::new();
    if dir.is_dir() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let version = name
                .strip_prefix(prefix)
                .and_then(|s| s.strip_suffix(".sdk"));
            if let Some(version) = version {
                if let Ok(parts) = version
                    .split('.')
                    .map(str::parse::<u32>)
                    .collect::<std::result::Result<Vec<_>, _>>()
                {
                    if entry.path().is_dir() {
                        versions.push((parts, entry.path()));
                    }
                }
            }
        }
    }
    versions.sort_by(|a, b| a.0.cmp(&b.0));
    versions.pop().map(|(_, p)| p).ok_or_else(|| {
        Error::msg(format!(
            "xcode-select: {} contains no {} SDK",
            developer.display(),
            platform.name()
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_paths_normalize_and_sdk_aliases_override_version_order() {
        let temp = tempfile::tempdir().unwrap();
        let dev = temp.path().join("Xcode Test.app/Contents/Developer");
        let pool = dev.join("Platforms/iPhoneOS.platform/Developer/SDKs");
        for name in ["iPhoneOS9.0.sdk", "iPhoneOS27.1.sdk", "iPhoneOS27.1.2.sdk"] {
            std::fs::create_dir_all(pool.join(name)).unwrap();
        }
        assert_eq!(normalize(&temp.path().join("Xcode Test.app")).unwrap(), dev);
        assert!(sdk_path(&dev, sdk::Platform::PhoneOs)
            .unwrap()
            .ends_with("iPhoneOS27.1.2.sdk"));
        std::os::unix::fs::symlink("iPhoneOS9.0.sdk", pool.join("iPhoneOS.sdk")).unwrap();
        assert!(sdk_path(&dev, sdk::Platform::PhoneOs)
            .unwrap()
            .ends_with("iPhoneOS9.0.sdk"));
        assert!(sdk_path(&dev, sdk::Platform::PhoneSim).is_err());
        assert!(normalize(temp.path()).is_err());
    }
}
