//! Project schema, Info.plist generation, `.app` assembly and `.ipa` writing.

use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use plist::{Date, Dictionary, Value};
use serde::{Deserialize, Serialize};
use zip::write::ExtendedFileOptions;
use zip::write::FileOptions;
use zip::CompressionMethod;

use crate::plistx::dict_with;
use crate::{Error, Result};

pub const SCHEMA_VERSION: u8 = 1;
pub const MIN_OS_VERSION: &str = "17.0";

/// `xtool.yml` — the packaging manifest for a SwiftPM-based iOS app.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PackSchema {
    pub version: Option<u8>,
    /// Bundle ID prefix: the final ID is `<orgID>.<product>`.
    #[serde(alias = "orgID")]
    pub org_id: Option<String>,
    /// Full bundle ID, overriding `orgID`.
    #[serde(alias = "bundleID")]
    pub bundle_id: Option<String>,
    /// SwiftPM product to package. Defaults to the package's only executable.
    pub product: Option<String>,
    /// The app's Info.plist: its keys win over the generated ones.
    pub info_path: Option<String>,
    pub entitlements_path: Option<String>,
    /// 60x60 PNG written as `AppIcon.png`.
    pub icon_path: Option<String>,
    pub resources: Option<Vec<String>>,
    pub extensions: Option<Vec<Extension>>,
    /// Leave the editor's build-server configuration alone.
    #[serde(alias = "skipLSP")]
    pub skip_lsp: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Extension {
    pub product: String,
    pub bundle_id: Option<String>,
    pub info_path: String,
    pub resources: Option<Vec<String>>,
    pub entitlements_path: Option<String>,
}

impl PackSchema {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)?;
        let schema: Self = serde_yaml::from_str(&text)?;
        schema.validate()?;
        Ok(schema)
    }

    /// Load `./xtool.yml`, falling back to the default schema.
    pub fn load_or_default(dir: &Path) -> Result<Self> {
        let path = dir.join("xtool.yml");
        if path.exists() {
            Self::load(&path)
        } else {
            Self::default().validated()
        }
    }

    pub fn validated(self) -> Result<Self> {
        self.validate()?;
        Ok(self)
    }

    pub fn validate(&self) -> Result<()> {
        if self.version.unwrap_or(SCHEMA_VERSION) != SCHEMA_VERSION {
            return Err(Error::msg(format!(
                "xtool.yml: unsupported schema version {}",
                self.version.unwrap_or(SCHEMA_VERSION)
            )));
        }
        if self.org_id.is_none() && self.bundle_id.is_none() {
            return Err(Error::msg(
                "xtool.yml: must specify either orgID or bundleID",
            ));
        }
        if let Some(icon) = &self.icon_path {
            if !is_png(icon) {
                return Err(Error::msg(format!(
                    "xtool.yml: iconPath should have a 'png' extension, got '{icon}'"
                )));
            }
        }
        Ok(())
    }

    pub fn bundle_id_for(&self, product: &str) -> String {
        match (&self.bundle_id, &self.org_id) {
            (Some(id), _) => id.clone(),
            (None, Some(org)) => format!("{org}.{product}"),
            (None, None) => unreachable!("rejected by validate"),
        }
    }

    /// Bundle ID this project ships: derived from `product` when one is set,
    /// otherwise the explicit `bundleID`. A project with neither has no default
    /// product to build, which is what `product()` reports.
    pub fn bundle_id(&self) -> Option<String> {
        self.product
            .as_deref()
            .map(|p| self.bundle_id_for(p))
            .or_else(|| self.bundle_id.clone())
    }

    pub fn is_valid(&self) -> bool {
        self.validate().is_ok()
    }
}

fn is_png(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("png"))
}

/// Inputs for a generated Info.plist.
pub struct AppInfo<'a> {
    pub bundle_id: &'a str,
    pub name: &'a str,
    pub executable: &'a str,
    pub version: &'a str,
    pub build: &'a str,
    pub min_os: &'a str,
    pub icon: Option<&'a str>,
    /// The project's own Info.plist (`infoPath`), which Xcode treats as the
    /// source: its keys win, after build settings like
    /// `$(PRODUCT_BUNDLE_IDENTIFIER)` are expanded.
    pub info_path: Option<&'a str>,
}

/// Generate the Info.plist for an iOS app bundle.
pub fn info_plist(info: &AppInfo) -> Value {
    dict_with(|d| {
        insert(d, "CFBundleDevelopmentRegion", "en");
        insert(d, "CFBundleDisplayName", info.name);
        insert(d, "CFBundleExecutable", info.executable);
        insert(d, "CFBundleIdentifier", info.bundle_id);
        insert(d, "CFBundleInfoDictionaryVersion", "6.0");
        insert(d, "CFBundleName", info.name);
        insert(d, "CFBundlePackageType", "APPL");
        insert(d, "CFBundleShortVersionString", info.version);
        insert(d, "CFBundleVersion", info.build);
        insert(d, "DTPlatformName", "iphoneos");
        insert(d, "LSRequiresIPhoneOS", Value::from(true));
        insert(d, "MinimumOSVersion", info.min_os);
        insert(
            d,
            "CFBundleSupportedPlatforms",
            Value::from(vec![Value::from("iPhoneOS")]),
        );
        insert(
            d,
            "UIDeviceFamily",
            Value::from(vec![Value::from(1i64), Value::from(2i64)]),
        );
        insert(
            d,
            "UISupportedInterfaceOrientations",
            Value::from(vec![
                Value::from("UIInterfaceOrientationPortrait"),
                Value::from("UIInterfaceOrientationLandscapeLeft"),
                Value::from("UIInterfaceOrientationLandscapeRight"),
            ]),
        );
        // Required since iOS 14: apps without a launch screen are killed at boot.
        insert(d, "UILaunchScreen", dict_with(|_| {}));
        if let Some(icon) = info.icon {
            icon_keys(d, icon, icon);
        }
    })
}

/// The app's Info.plist as Xcode builds it: the generated keys, overlaid
/// with the project's own plist (if any) after build-setting expansion.
pub fn app_info_plist(info: &AppInfo) -> Result<Value> {
    let mut plist = info_plist(info);
    let Some(path) = info.info_path else {
        return Ok(plist);
    };
    let user = plist::Value::from_file(path)
        .map_err(|e| Error::msg(format!("cannot read Info.plist {path}: {e}")))?
        .into_dictionary()
        .ok_or_else(|| Error::msg(format!("{path} is not a plist dictionary")))?;
    let settings = [
        ("PRODUCT_BUNDLE_IDENTIFIER", info.bundle_id),
        ("PRODUCT_NAME", info.name),
        ("PRODUCT_MODULE_NAME", info.name),
        ("TARGET_NAME", info.name),
        ("EXECUTABLE_NAME", info.executable),
        ("DEVELOPMENT_LANGUAGE", "en"),
        ("MARKETING_VERSION", info.version),
        ("CURRENT_PROJECT_VERSION", info.build),
        ("IPHONEOS_DEPLOYMENT_TARGET", info.min_os),
        ("PRODUCT_BUNDLE_PACKAGE_TYPE", "APPL"),
    ];
    let generated = plist
        .as_dictionary_mut()
        .expect("generated plist is a dictionary");
    for (key, value) in user {
        generated.insert(key, expand_settings(value, &settings));
    }
    Ok(plist)
}

/// Replace `$(NAME)` and `${NAME}` (also `$(NAME:modifier)`, modifier
/// ignored) in every string of `value`; unknown settings become empty, as
/// in Xcode.
fn expand_settings(value: Value, settings: &[(&str, &str)]) -> Value {
    match value {
        Value::String(s) => Value::String(expand_str(&s, settings)),
        Value::Array(a) => Value::Array(
            a.into_iter()
                .map(|v| expand_settings(v, settings))
                .collect(),
        ),
        Value::Dictionary(d) => Value::Dictionary(
            d.into_iter()
                .map(|(k, v)| (k, expand_settings(v, settings)))
                .collect(),
        ),
        other => other,
    }
}

fn expand_str(s: &str, settings: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('$') {
        out.push_str(&rest[..i]);
        let tail = &rest[i + 1..];
        let close = match tail.chars().next() {
            Some('(') => ')',
            Some('{') => '}',
            _ => {
                out.push('$');
                rest = tail;
                continue;
            }
        };
        let Some(end) = tail.find(close) else {
            out.push_str(&rest[i..]);
            return out;
        };
        let name = tail[1..end].split(':').next().unwrap_or("");
        out.push_str(
            settings
                .iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| *v)
                .unwrap_or(""),
        );
        rest = &tail[end + 1..];
    }
    out.push_str(rest);
    out
}

fn insert(d: &mut Dictionary, key: &str, value: impl Into<Value>) {
    d.insert(key.to_owned(), value.into());
}

/// The icon keys of a bundle, as iOS reads them: the asset-catalog name and the
/// PNG file the bundle carries. A generated plist has no catalog, so it uses
/// the file's own name for both.
pub fn icon_keys(d: &mut Dictionary, name: &str, file: &str) {
    insert(d, "CFBundleIconName", name);
    insert(d, "CFBundleIconFile", file);
    insert(
        d,
        "CFBundleIcons",
        dict_with(|icons| {
            icons.insert(
                "CFBundlePrimaryIcon".to_owned(),
                dict_with(|primary| {
                    primary.insert(
                        "CFBundleIconFiles".to_owned(),
                        Value::from(vec![Value::from(file)]),
                    );
                    primary.insert("CFBundleIconName".to_owned(), Value::from(name));
                }),
            );
        }),
    );
}

/// An `.app` bundle laid out on disk, ready to be zipped.
pub struct AppBundle {
    pub dir: PathBuf,
    pub name: String,
    pub bundle_id: String,
}

/// Assemble `<out_dir>/<product>.app` from a built binary plus resources.
pub fn assemble_app(
    out_dir: &Path,
    product: &str,
    binary: &Path,
    info: &AppInfo,
    resources: &[PathBuf],
    embedded: &[(String, PathBuf)],
    frameworks: &[PathBuf],
) -> Result<AppBundle> {
    let dir = out_dir.join(format!("{product}.app"));
    std::fs::create_dir_all(&dir)?;

    let executable = dir.join(info.executable);
    std::fs::copy(binary, &executable)?;
    set_executable(&executable)?;

    app_info_plist(info)?.to_file_xml(dir.join("Info.plist"))?;

    // The icon is written from the resource list once, by name, and must not be
    // copied a second time as a plain resource.
    let icon = info.icon.unwrap_or("");
    if !icon.is_empty() {
        if let Some(src) = resources.iter().find(|r| {
            r.file_name()
                .map(|n| n.to_string_lossy() == icon)
                .unwrap_or(false)
        }) {
            std::fs::copy(src, dir.join(icon))?;
        }
    }

    for resource in resources {
        let name = resource
            .file_name()
            .ok_or_else(|| Error::msg(format!("resource {resource:?} has no file name")))?;
        let target = dir.join(name);
        if resource.is_dir() {
            copy_item(resource, &target)?;
        } else if target != dir.join(icon) {
            std::fs::copy(resource, &target)?;
        }
    }

    // App extensions live in PlugIns/, each with its own bundle ID and Info.plist.
    for (name, src) in embedded {
        let target = dir.join("PlugIns").join(name);
        std::fs::create_dir_all(dir.join("PlugIns"))?;
        copy_item(src, &target)?;
    }

    // Dynamic code rides in Frameworks/, which the loader finds through the
    // `@executable_path/Frameworks` rpath the build passes to the linker.
    if !frameworks.is_empty() {
        let frameworks_dir = dir.join("Frameworks");
        std::fs::create_dir_all(&frameworks_dir)?;
        for src in frameworks {
            let name = src
                .file_name()
                .ok_or_else(|| Error::msg(format!("framework {src:?} has no file name")))?;
            let target = frameworks_dir.join(name);
            if src.is_dir() {
                copy_item(src, &target)?;
            } else {
                std::fs::copy(src, &target)?;
            }
        }
    }

    Ok(AppBundle {
        dir,
        name: product.to_owned(),
        bundle_id: info.bundle_id.to_owned(),
    })
}

/// Assemble `<out_dir>/<product>.appex` for an app extension: the project's own
/// Info.plist with the iOS keys filled in, the built binary, its resources and
/// its entitlements. `assemble_app` copies the result into `PlugIns/`.
pub fn assemble_extension(
    out_dir: &Path,
    app_bundle_id: &str,
    extension: &Extension,
    binary: &Path,
    min_os: &str,
    build: &str,
) -> Result<AppBundle> {
    let dir = out_dir.join(format!("{}.appex", extension.product));
    std::fs::create_dir_all(&dir)?;

    let mut plist = plist::Value::from_file(&extension.info_path)
        .map_err(|e| Error::msg(format!("cannot read {}: {e}", extension.info_path)))?
        .into_dictionary()
        .ok_or_else(|| Error::msg(format!("{} is not a plist dictionary", extension.info_path)))?;

    let executable = plist
        .get("CFBundleExecutable")
        .and_then(|v| v.as_string())
        .unwrap_or(&extension.product)
        .to_owned();
    // An extension's ID must sit under the app's, which is what the profile's
    // wildcard and the signing team prefix are matched against.
    let bundle_id = extension
        .bundle_id
        .clone()
        .unwrap_or_else(|| format!("{app_bundle_id}.{}", extension.product));
    fill_ios_defaults(&mut plist, &bundle_id, &executable, min_os, build, "XPC!");
    Value::Dictionary(plist).to_file_xml(dir.join("Info.plist"))?;

    let target = dir.join(&executable);
    std::fs::copy(binary, &target)?;
    set_executable(&target)?;

    for resource in extension.resources.clone().unwrap_or_default() {
        let path = PathBuf::from(&resource);
        let name = path
            .file_name()
            .ok_or_else(|| Error::msg(format!("resource {resource} has no file name")))?;
        if path.is_dir() {
            copy_item(&path, &dir.join(name))?;
        } else {
            std::fs::copy(&path, dir.join(name))?;
        }
    }

    // Signing reads the entitlements from the bundle, under the name Xcode uses.
    if let Some(path) = extension.entitlements_path.as_deref() {
        std::fs::copy(path, dir.join(format!("{executable}.entitlements")))
            .map_err(|e| Error::msg(format!("cannot read entitlements {path}: {e}")))?;
    }

    Ok(AppBundle {
        dir,
        name: extension.product.clone(),
        bundle_id,
    })
}

/// Keys every iOS bundle needs, added only where the project's own plist did not
/// set them, so a hand-written Info.plist keeps the values it declares.
/// `package_type` is the bundle's `CFBundlePackageType`: `APPL` for an app,
/// `XPC!` for an extension, which is what a generated plist declares.
pub(crate) fn fill_ios_defaults(
    d: &mut Dictionary,
    bundle_id: &str,
    executable: &str,
    min_os: &str,
    build: &str,
    package_type: &str,
) {
    let defaults = [
        ("CFBundleIdentifier", Value::from(bundle_id)),
        ("CFBundleExecutable", Value::from(executable)),
        ("CFBundleInfoDictionaryVersion", Value::from("6.0")),
        ("CFBundleName", Value::from(executable)),
        ("CFBundlePackageType", Value::from(package_type)),
        ("CFBundleShortVersionString", Value::from("1.0")),
        ("CFBundleVersion", Value::from(build)),
        ("DTPlatformName", Value::from("iphoneos")),
        ("MinimumOSVersion", Value::from(min_os)),
        ("LSRequiresIPhoneOS", Value::from(true)),
        (
            "CFBundleSupportedPlatforms",
            Value::from(vec![Value::from("iPhoneOS")]),
        ),
    ];
    for (key, value) in defaults {
        if !d.contains_key(key) {
            d.insert(key.to_owned(), value);
        }
    }
}

/// The code and resources SwiftPM built next to the executable, which have to
/// travel inside the app bundle.
#[derive(Debug, Default)]
pub struct BuildProducts {
    /// Resource bundles, e.g. `Hello_Resources.bundle`, copied to the app root.
    pub bundles: Vec<PathBuf>,
    /// `libX.dylib` files and dynamic `.framework` bundles, copied to
    /// `Frameworks/`.
    pub frameworks: Vec<PathBuf>,
}

/// Read a SwiftPM build directory for the products that ship with the app.
///
/// A target's resources land in `<package>_<target>.bundle`, a dynamic library
/// product as `lib<name>.dylib` (or `lib<name>.so`, the Android-style name the
/// stack gives Mach-O dylibs), and a binary target as `<name>.framework`. A
/// framework whose binary is a static archive is skipped: it is already linked
/// into the executable, and iOS refuses to load a fat/static framework.
pub fn swift_build_products(bin_dir: &Path) -> Result<BuildProducts> {
    let mut out = BuildProducts::default();
    for entry in std::fs::read_dir(bin_dir)? {
        let path = entry?.path();
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        if path.is_dir() {
            if name.ends_with(".bundle") {
                out.bundles.push(path);
            } else if let Some(module) = name.strip_suffix(".framework") {
                if !is_static_archive(&path.join(module)) {
                    out.frameworks.push(path);
                }
            }
        } else if name.starts_with("lib") && (name.ends_with(".dylib") || name.ends_with(".so")) {
            // The stack names Mach-O dylibs `lib<name>.so` (Android naming).
            out.frameworks.push(path);
        }
    }
    out.bundles.sort();
    out.frameworks.sort();
    Ok(out)
}

/// True when a framework's binary is a static archive (`!<arch>`/`!<thin>`).
fn is_static_archive(binary: &Path) -> bool {
    use std::io::Read;
    let mut head = [0u8; 8];
    let read = std::fs::File::open(binary).and_then(|mut f| f.read(&mut head));
    matches!(read, Ok(n) if head[..n].starts_with(b"!<arch>") || head[..n].starts_with(b"!<thin>"))
}

/// Copy a file, a whole tree, or a link, the way Foundation's `copyItem` does:
/// symlinks are copied as links, never as the trees they name. Xcode's SDKs
/// link their frameworks into themselves (Ruby.framework's headers link back
/// into their own directory), so following links copies trees twice over and
/// walks chains that end only when link resolution runs out.
pub(crate) fn copy_item(from: &Path, to: &Path) -> Result<()> {
    let meta = from.symlink_metadata()?;
    if meta.is_dir() {
        std::fs::create_dir_all(to)?;
        for entry in std::fs::read_dir(from)? {
            let entry = entry?;
            copy_item(&entry.path(), &to.join(entry.file_name()))?;
        }
    } else if meta.is_symlink() {
        std::os::unix::fs::symlink(std::fs::read_link(from)?, to)?;
    } else {
        std::fs::copy(from, to)?;
    }
    Ok(())
}

fn set_executable(path: &Path) -> Result<()> {
    let mode = std::fs::metadata(path)?.permissions().mode() | 0o111;
    std::fs::set_permissions(path, Permissions::from_mode(mode))?;
    Ok(())
}

/// Zip entry options. `FileOptions` is generic over its extension type and
/// `Default` is implemented for every one of them, so the type must be pinned.
type ZipOptions = FileOptions<'static, 'static, ExtendedFileOptions>;

fn dir_options() -> ZipOptions {
    FileOptions::default().unix_permissions(0o755)
}

/// The synthetic package that turns a library product into an app executable.
///
/// SwiftPM has no iOS app product type, so a project declares its app as a
/// library and `xtool` writes a throwaway package that depends on the project
/// by path and holds one executable target per product. The target's only
/// source is an empty C file; the `@main` struct comes from the library.
pub struct Builder {
    pub dir: PathBuf,
    /// The generated executable target: `<product>-App`.
    pub target: String,
}

/// Where the generated builder package lives inside a project.
pub const BUILDER_DIR: &str = "xtool/.xtool-tmp";

impl Builder {
    pub fn target_name(product: &str) -> String {
        format!("{product}-App")
    }

    /// Write the builder package for `product` into `root`. The build reads
    /// products from `<root>/.build`, so `--scratch-path .build` is what ties
    /// the two together.
    pub fn generate(root: &Path, product: &str, min_os: &str) -> Result<Self> {
        let dir = root.join(BUILDER_DIR);
        if dir.exists() {
            std::fs::remove_dir_all(&dir)?;
        }
        std::fs::create_dir_all(&dir)?;

        let target = Self::target_name(product);
        std::fs::write(
            dir.join("Package.swift"),
            format!(
                "// swift-tools-version: 6.0\n\
                 import PackageDescription\n\
                 let package = Package(\n\
                 \x20   name: \"{product}-Builder\",\n\
                 \x20   platforms: [\n\
                 \x20       .iOS(\"{min_os}\"),\n\
                 \x20   ],\n\
                 \x20   dependencies: [\n\
                 \x20       .package(name: \"RootPackage\", path: \"../..\"),\n\
                 \x20   ],\n\
                 \x20   targets: [\n\
                 \x20       .executableTarget(\n\
                 \x20           name: \"{target}\",\n\
                 \x20           dependencies: [\n\
                 \x20               .product(name: \"{product}\", package: \"RootPackage\"),\n\
                 \x20           ],\n\
                 \x20           linkerSettings: [\n\
                 \x20               .unsafeFlags([\n\
                 \x20                   \"-Xlinker\", \"-rpath\", \"-Xlinker\",\n\
                 \x20                   \"@executable_path/Frameworks\",\n\
                 \x20               ]),\n\
                 \x20           ]\n\
                 \x20       )\n\
                 \x20   ]\n\
                 )\n"
            ),
        )?;

        // A target needs at least one source file. The launcher carries a
        // weak `main` so the binary links when the app declares no entry of
        // its own. An app's `@main` is a strong `main` in the library the
        // launcher links statically, and it wins: a strong stub would be a
        // duplicate symbol, and the binary would never run the app.
        let sources = dir.join("Sources").join(&target);
        std::fs::create_dir_all(&sources)?;
        std::fs::write(
            sources.join("stub.c"),
            "__attribute__((weak)) int main(void) {\n    return 0;\n}\n",
        )?;

        Ok(Self { dir, target })
    }
}

/// Zip the bundle as an `.ipa`: everything under `Payload/`.
pub fn write_ipa(app: &AppBundle, out: &Path) -> Result<()> {
    write_ipa_at(&app.dir, out)
}

/// Zip any `.app` directory as an `.ipa`. A bundle that was already assembled
/// — by `xtool` or by an external tool — installs the same way.
pub fn write_ipa_at(app_dir: &Path, out: &Path) -> Result<()> {
    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = std::fs::File::create(out)?;
    let mut zip = zip::ZipWriter::new(std::io::BufWriter::new(file));

    // Installations want the bundle directory itself, ".app" suffix included,
    // so the zip layout follows the directory on disk rather than `product`.
    let bundle = app_dir
        .file_name()
        .ok_or_else(|| Error::msg(format!("bundle {} has no file name", app_dir.display())))?
        .to_string_lossy()
        .into_owned();
    let root = PathBuf::from("Payload").join(&bundle);

    zip.add_directory("Payload/", dir_options())?;
    zip.add_directory(format!("{}/", root.display()), dir_options())?;

    write_tree(&mut zip, app_dir, &root)?;
    zip.finish()?;
    Ok(())
}

fn write_tree(
    zip: &mut zip::ZipWriter<std::io::BufWriter<std::fs::File>>,
    dir: &Path,
    prefix: &Path,
) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = prefix.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            zip.add_directory(format!("{}/", name.display()), dir_options())?;
            write_tree(zip, &path, &name)?;
        } else {
            let mode = entry.metadata()?.permissions().mode() & 0o777;
            let opts: ZipOptions = FileOptions::default()
                .compression_method(CompressionMethod::Deflated)
                .unix_permissions(mode);
            zip.start_file(name.display().to_string(), opts)?;
            use std::io::Write;
            zip.write_all(&std::fs::read(&path)?)?;
        }
    }
    Ok(())
}

/// Timestamp for `CFBundleVersion` builds generated by `xtool dev`.
pub fn build_number() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default();
    Date::from_xml_format(
        &chrono::DateTime::from_timestamp(now as i64, 0)
            .unwrap_or_default()
            .to_rfc3339(),
    )
    .map(|_| format!("{now}"))
    .unwrap_or_default()
}
