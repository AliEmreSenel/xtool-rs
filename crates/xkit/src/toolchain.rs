//! Locating the Swift toolchain and driving iOS cross-compiled builds.
//!
//! xtool does not implement a Swift compiler; it drives the upstream SwiftPM
//! Swift SDK mechanism (`swift sdk install <darwin-sdk.tar.gz>`, then
//! `--swift-sdk <name>`), which is how Swift itself ships cross-compilation.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::{Error, Result};

pub const IOS_TRIPLE: &str = "arm64-apple-ios";

/// The Swift SDK name SwiftPM registers for the iOS 17.x Darwin SDK.
pub const DEFAULT_SWIFT_SDK: &str = "arm64-apple-ios";

pub fn swift_binary() -> Result<PathBuf> {
    if let Some(p) = std::env::var_os("XTOOL_SWIFT") {
        return Ok(PathBuf::from(p));
    }
    which("swift").ok_or_else(|| {
        Error::msg("cannot find `swift` on PATH. Install the Swift toolchain (https://swift.org/download).")
    })
}

pub fn which(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?).find_map(|dir| {
        let candidate = dir.join(name);
        candidate.is_file().then_some(candidate)
    })
}

/// The toolchain's own binary named `name`: the one beside `swift`, else PATH's.
///
/// `swift` is usually a link into the toolchain, and the drivers belong beside
/// the toolchain, not beside the link: `/usr/bin/swift` is the same compiler as
/// `/usr/lib/swift/usr/bin/swift`, but the `clang` that sits next to it in
/// `/usr/bin` is the host's - free to be a newer LLVM than the one compiled
/// into swiftc, with builtins swiftc's importer will not parse.
pub fn driver(swift: &Path, name: &str) -> Result<PathBuf> {
    let swift = std::fs::canonicalize(swift).unwrap_or_else(|_| swift.to_path_buf());
    let sibling = swift.parent().unwrap_or(Path::new("")).join(name);
    if sibling.is_file() {
        return Ok(sibling);
    }
    which(name).ok_or_else(|| {
        Error::msg(format!(
            "cannot find {name}; it ships with the Swift toolchain"
        ))
    })
}

/// `(major, minor, patch)` from `swift --version`.
pub fn swift_version() -> Result<(u32, u32, u32)> {
    let out = Command::new(swift_binary()?).arg("--version").output()?;
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        if let Some(idx) = line.find("version ") {
            let version = line[idx + "version ".len()..]
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .split('-')
                .next()
                .unwrap_or_default();
            let mut parts = version
                .split('.')
                .map(|p| p.parse::<u32>().unwrap_or_default());
            return Ok((
                parts.next().unwrap_or_default(),
                parts.next().unwrap_or_default(),
                parts.next().unwrap_or_default(),
            ));
        }
    }
    Err(Error::msg(format!(
        "cannot parse swift version from: {text}"
    )))
}

/// Swift SDKs registered with SwiftPM (`swift sdk list`).
pub fn sdk_list() -> Result<Vec<String>> {
    let out = Command::new(swift_binary()?)
        .args(["sdk", "list"])
        .stderr(Stdio::piped())
        .output();
    match out {
        Ok(o) if o.status.success() => Ok(String::from_utf8_lossy(&o.stdout)
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with("SDK:"))
            .map(|l| l.trim_matches('\'').to_owned())
            .filter(|l| l.starts_with(|c: char| c.is_ascii_alphanumeric()))
            .collect()),
        _ => Ok(Vec::new()),
    }
}

pub fn ios_sdk_installed() -> Result<bool> {
    Ok(sdk_list()?.iter().any(|n| n.contains("ios")))
}

/// Install a Swift SDK bundle (`.tar.gz`) into the user's SwiftPM SDK directory.
pub fn sdk_install(path: &Path) -> Result<()> {
    let status = Command::new(swift_binary()?)
        .args(["sdk", "install", &path.to_string_lossy(), "--force"])
        .status()?;
    if !status.success() {
        return Err(Error::msg(format!("swift sdk install failed: {status}")));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Configuration {
    Debug,
    Release,
}

impl Configuration {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Debug => "debug",
            Self::Release => "release",
        }
    }
}

/// Build arguments for a `swift build` of an iOS product.
pub fn build_args(
    package: &Path,
    sdk: &str,
    config: Configuration,
    extra: &[String],
) -> Vec<String> {
    let mut args = vec![
        "build".to_owned(),
        "--swift-sdk".to_owned(),
        sdk.to_owned(),
        "--configuration".to_owned(),
        config.as_str().to_owned(),
        // The build's tasks run unsandboxed. A sandboxed task's spawn sees a
        // mounted root, and on Linux the sandbox mounts none of the
        // checkout's tree: the resource tool a package's build spawns is
        // invisible to it, and the spawn fails as "not an executable file"
        // for a stub the shell runs in one call. On macOS the tool lives in
        // the toolchain, which the sandbox mounts; here it lives with the
        // package, so the spawn runs outside the sandbox.
        "--disable-sandbox".to_owned(),
        "--package-path".to_owned(),
        package.display().to_string(),
    ];
    args.extend(extra.iter().cloned());
    args
}

/// Build the product, returning the path to the built executable.
///
/// SDKROOT is cleared: an inherited macOS SDKROOT makes the Swift driver pick
/// the wrong target triple.
pub fn build(
    package: &Path,
    sdk: &str,
    config: Configuration,
    product: &str,
    extra: &[String],
) -> Result<PathBuf> {
    build_with(package, package, sdk, config, product, extra)
}

/// Where SwiftPM places a product built for a given Swift SDK.
pub fn binary_path(
    package: &Path,
    sdk: &str,
    config: Configuration,
    product: &str,
) -> Result<PathBuf> {
    let build_dir = package.join(".build");
    if !build_dir.exists() {
        return Err(Error::msg(format!(
            "{build_dir:?} does not exist; did `swift build` run?"
        )));
    }
    // SwiftPM uses `.build/<sdk-name>/<config>/`, with the triple as the sdk
    // name when a Swift SDK is selected by name.
    let mut candidates = vec![
        build_dir.join(sdk).join(config.as_str()).join(product),
        build_dir
            .join(IOS_TRIPLE)
            .join(config.as_str())
            .join(product),
        build_dir.join(config.as_str()).join(product),
    ];
    // Directory names are unstable across SwiftPM versions: scan for one that
    // matches the triple.
    for entry in std::fs::read_dir(&build_dir)
        .into_iter()
        .flatten()
        .flatten()
    {
        let name = entry.file_name().to_string_lossy().to_lowercase();
        if name.contains("apple-ios") {
            candidates.push(entry.path().join(config.as_str()).join(product));
        }
    }
    candidates.into_iter().find(|p| p.is_file()).ok_or_else(|| {
        Error::msg(format!(
            "cannot find built product '{product}' under {build_dir:?}"
        ))
    })
}

/// The package manifest: `Package.swift`, or the version-specific
/// `Package@swift-<version>.swift` manifest when only one of those exists.
fn manifest_text(package: &Path) -> Result<String> {
    for name in manifest_names_in(package) {
        if let Ok(text) = std::fs::read_to_string(&name) {
            return Ok(text);
        }
    }
    Err(Error::msg(format!(
        "cannot find a package manifest in {}",
        package.display()
    )))
}

fn manifest_names_in(package: &Path) -> Vec<PathBuf> {
    let plain = package.join("Package.swift");
    let mut names = vec![plain.clone()];
    if !plain.exists() {
        // Version-specific manifests: Package@swift-6.1.swift and friends.
        names.extend(
            std::fs::read_dir(package)
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    let name = p.file_name().unwrap_or_default().to_string_lossy();
                    name.starts_with("Package@swift-") && name.ends_with(".swift")
                }),
        );
    }
    names
}

/// True when the directory holds a package manifest.
pub fn has_manifest(package: &Path) -> bool {
    manifest_names_in(package).iter().any(|p| p.is_file())
}

/// The `name:` of every entry written as `marker("…")` in the manifest. The
/// name has to be read out of the text between the marker and *that* entry's
/// own closing paren, not the text after it.
fn manifest_names(text: &str, marker: &str) -> Vec<String> {
    text.match_indices(marker)
        .filter_map(|(i, m)| {
            text.get(i + m.len()..)
                .and_then(|tail| tail.split_once(')'))
        })
        .filter_map(|(rest, _)| {
            rest.split("name:")
                .nth(1)
                .and_then(|s| s.split('"').nth(1))
                .map(str::to_owned)
        })
        .collect()
}

/// `.executableTarget` names.
pub fn swift_executables(package: &Path) -> Result<Vec<String>> {
    Ok(manifest_names(
        &manifest_text(package)?,
        ".executableTarget(",
    ))
}

/// `.library` product names. SwiftPM has no iOS app product type, so an xtool
/// project declares its app as a library and the executable is generated.
pub fn swift_library_products(package: &Path) -> Result<Vec<String>> {
    Ok(manifest_names(&manifest_text(package)?, ".library("))
}

/// Products `xtool` can package: the app's library product first, then plain
/// executables.
pub fn swift_products(package: &Path) -> Result<Vec<String>> {
    let mut products = swift_library_products(package)?;
    for name in swift_executables(package)? {
        if !products.contains(&name) {
            products.push(name);
        }
    }
    Ok(products)
}

/// The iOS deployment target declared in the manifest, e.g. `17.0`. Accepts
/// both spellings SwiftPM documents: `.iOS(.v17)` and `.iOS("17.2")`.
pub fn swift_deployment_target(package: &Path) -> Result<String> {
    let text = manifest_text(package)?;
    let default = crate::pack::MIN_OS_VERSION.to_owned();
    let Some(head) = text
        .match_indices(".iOS(")
        .next()
        .and_then(|(i, m)| text.get(i + m.len()..))
        .map(|rest| rest.split(')').next().unwrap_or_default().trim().to_owned())
    else {
        return Ok(default);
    };
    let version = head
        .trim_start_matches(".v")
        .trim_matches('"')
        .replace('_', ".");
    match version.split_once('.') {
        Some((major, minor)) if major.chars().all(|c| c.is_ascii_digit()) => {
            Ok(format!("{major}.{minor}"))
        }
        None if !version.is_empty() && version.chars().all(|c| c.is_ascii_digit()) => {
            Ok(format!("{version}.0"))
        }
        _ => Ok(default),
    }
}

/// Swift 6.4 added `swift package experimental-build-server`, which is what
/// sourcekit-lsp uses to learn the iOS build settings.
pub fn swift_supports_bsp() -> Result<bool> {
    let (major, minor, _) = swift_version()?;
    Ok((major, minor) >= (6, 4))
}

/// Unregister a Swift SDK from SwiftPM.
pub fn sdk_remove(name: &str) -> Result<()> {
    let status = Command::new(swift_binary()?)
        .args(["sdk", "remove", name])
        .status()?;
    if !status.success() {
        return Err(Error::msg(format!(
            "swift sdk remove {name} failed: {status}"
        )));
    }
    Ok(())
}

/// `swift package experimental-build-server`, speaking Build Server Protocol
/// over stdin/stdout. Blocks for the life of the editor connection.
pub fn build_server(package: &Path, sdk: &str, config: Configuration) -> Result<()> {
    let mut args = vec![
        "package".to_owned(),
        "experimental-build-server".to_owned(),
        "--disable-automatic-resolution".to_owned(),
        "--scratch-path".to_owned(),
        ".build/index-build".to_owned(),
        "--experimental-skip-acquiring-lock".to_owned(),
    ];
    args.extend(build_args(package, sdk, config, &[]).into_iter().skip(1));
    let status = Command::new(swift_binary()?)
        .args(args)
        .env_remove("SDKROOT")
        .status()?;
    if !status.success() {
        return Err(Error::msg(format!("build server exited: {status}")));
    }
    Ok(())
}

/// Build `package`, with the scratch directory under `root`, which is where the
/// products are read from. `root` is the working directory, so a relative
/// `--scratch-path` in `extra` is resolved against it.
pub fn build_with(
    root: &Path,
    package: &Path,
    sdk: &str,
    config: Configuration,
    product: &str,
    extra: &[String],
) -> Result<PathBuf> {
    let status = Command::new(swift_binary()?)
        .args(build_args(package, sdk, config, extra))
        // Swift 6.4 builds with SwiftBuild by default, and SwiftBuild on
        // Linux registers only the platforms of the toolchain's developer
        // directory, which carries no Darwin one: an iOS build stops at
        // "unable to find platform for 'iphoneos'". The native engine builds
        // the Swift SDK's triple and writes the layout binary_path reads, as
        // the Xcode-project build does for its packages.
        .args(["--build-system", "native"])
        .current_dir(root)
        .env_remove("SDKROOT")
        .status()?;
    if !status.success() {
        return Err(Error::msg(format!("swift build failed: {status}")));
    }
    binary_path(root, sdk, config, product)
}
