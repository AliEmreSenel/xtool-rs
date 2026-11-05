//! sw_vers-style host metadata queries without executing os-release contents.

use std::collections::BTreeMap;
use std::path::Path;

use crate::{Error, Result};

const USAGE: &str =
    "Usage: sw_vers [-productName | -productVersion | -buildVersion | -productVersionExtra]\n\
Reports host OS metadata. XTOOL_SYSTEM_VERSION_PLIST selects explicit Apple-style metadata.\n";

#[derive(Debug)]
struct Version {
    name: String,
    version: String,
    build: String,
    extra: String,
}

impl Version {
    fn from_plist(path: &Path) -> Result<Self> {
        let value = plist::Value::from_file(path)?;
        let dict = value
            .as_dictionary()
            .ok_or_else(|| Error::msg(format!("{} is not a version dictionary", path.display())))?;
        let required = |key: &str| -> Result<String> {
            dict.get(key)
                .and_then(|v| v.as_string())
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| Error::msg(format!("{} has no {key}", path.display())))
        };
        Ok(Self {
            name: required("ProductName")?,
            version: required("ProductVersion")?,
            build: required("ProductBuildVersion")?,
            extra: dict
                .get("ProductVersionExtra")
                .and_then(|v| v.as_string())
                .unwrap_or("")
                .into(),
        })
    }

    fn from_os_release(text: &str, kernel: &str) -> Result<Self> {
        let mut values = BTreeMap::new();
        for line in text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
        {
            if let Some((key, value)) = line.split_once('=') {
                values.insert(key.trim(), unquote(value.trim())?);
            }
        }
        let field = |names: &[&str]| {
            names
                .iter()
                .find_map(|name| values.get(name).filter(|v| !v.is_empty()).cloned())
        };
        let version =
            field(&["VERSION_ID", "VERSION", "BUILD_ID"]).unwrap_or_else(|| kernel.into());
        if version.is_empty() {
            return Err(Error::msg("sw_vers: host metadata contains no OS version"));
        }
        Ok(Self {
            name: field(&["NAME", "PRETTY_NAME", "ID"]).unwrap_or_else(|| "Linux".into()),
            build: field(&["BUILD_ID"]).unwrap_or_else(|| {
                if kernel.is_empty() {
                    version.clone()
                } else {
                    kernel.into()
                }
            }),
            version,
            extra: String::new(),
        })
    }
}

/// os-release follows shell quoting rules, but its values are data. In
/// particular, dollar signs and backticks must never execute commands.
fn unquote(value: &str) -> Result<String> {
    let Some(quote) = value.chars().next().filter(|c| *c == '\'' || *c == '"') else {
        return Ok(value.to_owned());
    };
    if value.len() < 2 || !value.ends_with(quote) {
        return Err(Error::msg("sw_vers: unterminated quote in os-release"));
    }
    let inner = &value[1..value.len() - 1];
    if quote == '\'' {
        return Ok(inner.to_owned());
    }
    let mut out = String::new();
    let mut chars = inner.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\'
            && chars
                .peek()
                .is_some_and(|c| matches!(c, '\\' | '"' | '$' | '`'))
        {
            out.push(chars.next().unwrap());
        } else {
            out.push(ch);
        }
    }
    Ok(out)
}

fn host_version() -> Result<Version> {
    if let Some(path) = std::env::var_os("XTOOL_SYSTEM_VERSION_PLIST") {
        return Version::from_plist(Path::new(&path));
    }
    if cfg!(target_os = "macos") {
        return Version::from_plist(Path::new(
            "/System/Library/CoreServices/SystemVersion.plist",
        ));
    }
    for path in ["/etc/os-release", "/usr/lib/os-release"] {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                let kernel =
                    std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default();
                return Version::from_os_release(&text, kernel.trim());
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Err(Error::msg(
        "sw_vers: no host OS metadata; set XTOOL_SYSTEM_VERSION_PLIST to a SystemVersion.plist",
    ))
}

pub fn run(args: &[String]) -> Result<String> {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let field = match args.as_slice() {
        ["--help" | "-h"] => return Ok(USAGE.into()),
        [] => None,
        [flag @ ("-productName" | "-productVersion" | "-buildVersion" | "-productVersionExtra")] => {
            Some(*flag)
        }
        _ => return Err(Error::msg(format!("sw_vers: invalid arguments\n{USAGE}"))),
    };
    let version = host_version()?;
    Ok(match field {
        Some("-productName") => format!("{}\n", version.name),
        Some("-productVersion") => format!("{}\n", version.version),
        Some("-buildVersion") => format!("{}\n", version.build),
        Some("-productVersionExtra") => format!("{}\n", version.extra),
        _ => format!(
            "ProductName:\t{}\nProductVersion:\t{}\nBuildVersion:\t{}\n",
            version.name, version.version, version.build
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_metadata_is_parsed_as_data_and_handles_rolling_releases() {
        let version = Version::from_os_release("# comment\nNAME=\"Example \\\"Linux\\\" $(whoami) `uname`\"\nVERSION_ID='24.04'\nBUILD_ID=build-7\n", "6.1").unwrap();
        assert_eq!(version.name, "Example \"Linux\" $(whoami) `uname`");
        assert_eq!(version.version, "24.04");
        assert_eq!(version.build, "build-7");
        let rolling = Version::from_os_release("NAME=Arch\nBUILD_ID=rolling\n", "6.2").unwrap();
        assert_eq!(rolling.version, "rolling");
        let no_build = Version::from_os_release("NAME=Debian\nVERSION_ID=12\n", "6.1").unwrap();
        assert_eq!(no_build.build, "6.1");
        assert!(Version::from_os_release("NAME=\"missing quote", "6.1").is_err());
    }
}
