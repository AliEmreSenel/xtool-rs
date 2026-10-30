//! Building a real `.xcodeproj` target: compiling its sources, linking its
//! binary and assembling its `.app` bundle.
//!
//! The compilers are the toolchain's own. clang compiles the C-family sources
//! one by one; swiftc compiles every Swift source as one module and links the
//! result together with those objects, which is what carries `@main` into the
//! executable. The SDK bundle's `swift-sdk.json` and `toolset.json` name the
//! SDK directory, the search paths and the linker, so a build reads the same
//! files SwiftPM's `--swift-sdk` reads — the Swift driver has no toolset
//! support of its own, so the paths are handed over by hand.
//!
//! Two Xcode build tools have no Linux equivalent, and a bundle that needs
//! them hears about it as a warning, never as a silent gap: an asset catalog
//! is not compiled (there is no `actool`; the app icon is taken out as a PNG)
//! and `.metal` sources are not compiled.

use std::path::{Path, PathBuf};
use std::process::Command;

use plist::{Dictionary, Value};
use serde::Deserialize;

use crate::pack::{self, AppBundle, AppInfo};
use crate::pbxproj::{self, FileType, Link, Settings, Source, Target};
use crate::plistx::{dict_with, DictExt};
use crate::sdk::SdkPaths;
use crate::{toolchain, Error, Result};

/// The compiler drivers one build runs.
pub struct Tools {
    pub swiftc: PathBuf,
    pub clang: PathBuf,
}

impl Tools {
    /// swiftc and clang from the Swift toolchain.
    pub fn find() -> Result<Tools> {
        let swift = toolchain::swift_binary()?;
        Ok(Tools {
            swiftc: driver(&swift, "swiftc")?,
            clang: driver(&swift, "clang")?,
        })
    }
}

/// The toolchain's own binary named `name`: the one beside `swift`, else PATH's.
fn driver(swift: &Path, name: &str) -> Result<PathBuf> {
    let sibling = swift.parent().unwrap_or(Path::new("")).join(name);
    if sibling.is_file() {
        return Ok(sibling);
    }
    toolchain::which(name).ok_or_else(|| {
        Error::msg(format!(
            "cannot find {name}; it ships with the Swift toolchain"
        ))
    })
}

/// What a build runs on: the target, its settings, the SDK it compiles against
/// and the directory it writes to.
pub struct Request<'a> {
    pub target: Target<'a>,
    pub settings: Settings,
    pub sdk: &'a SdkPaths,
    pub out_dir: &'a Path,
    pub tools: &'a Tools,
}

/// One target build's result.
pub struct Build {
    /// The `.app` bundle on disk, ready to be signed.
    pub app: AppBundle,
    /// What the build could not do, which the caller prints.
    pub warnings: Vec<String>,
}

/// The target triple a build compiles for: an architecture, a platform and the
/// deployment target, spelled the way the compilers want it.
pub fn triple(arch: &str, deployment_target: &str) -> String {
    format!("{arch}-apple-ios{deployment_target}")
}

/// `SWIFT_VERSION` names a language version; swiftc wants the major form:
/// "5.0" and "6.0" both name Swift 5 and 6, "4.2" stays 4.2.
pub fn language_version(setting: &str) -> &str {
    let version = setting.trim();
    match version.strip_suffix(".0") {
        Some(major) if !major.is_empty() => major,
        _ => version,
    }
}

/// The Swift module name: the product name made into an identifier.
pub fn module_name(product: &str) -> String {
    let mut name = String::new();
    for c in product.chars() {
        name.push(if c.is_ascii_alphanumeric() || c == '_' {
            c
        } else {
            '_'
        });
    }
    if name.starts_with(|c: char| c.is_ascii_digit()) {
        name.insert(0, '_');
    }
    if name.is_empty() {
        return "App".to_owned();
    }
    name
}

/// The object file for one source: the stem names it, the hash of the full path
/// keeps two `util.c` files from writing over each other.
pub fn object_name(source: &Path) -> String {
    let stem = source
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in source.to_string_lossy().as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{stem}-{hash:016x}.o")
}

/// GCC's optimization level as a clang flag. No setting leaves clang's default.
pub fn c_optimization(level: Option<&str>) -> Option<String> {
    match level?.trim() {
        "" => None,
        "fast" => Some("-Ofast".to_owned()),
        level => Some(format!("-O{level}")),
    }
}

/// The pixels one icon entry covers: `size` times the square of `scale`.
pub fn image_area(size: Option<&str>, scale: Option<&str>) -> u64 {
    let area = size
        .and_then(|size| size.split_once('x'))
        .and_then(|(width, height)| Some((width.parse::<u64>().ok()?, height.parse::<u64>().ok()?)))
        .map(|(width, height)| width * height)
        .unwrap_or(0);
    let scale = scale
        .and_then(|scale| scale.strip_suffix('x'))
        .and_then(|scale| scale.parse::<u64>().ok())
        .unwrap_or(1);
    area * scale * scale
}

/// The PNG to ship for the app icon: the largest image of the icon set inside
/// an asset catalog, as the set's own `Contents.json` describes it.
pub fn app_icon(catalog: &Path, name: &str) -> Result<Option<PathBuf>> {
    #[derive(Deserialize)]
    struct Set {
        images: Vec<Image>,
    }
    #[derive(Deserialize)]
    struct Image {
        filename: Option<String>,
        size: Option<String>,
        scale: Option<String>,
    }

    let dir = catalog.join(format!("{name}.appiconset"));
    let file = dir.join("Contents.json");
    let text = match std::fs::read_to_string(&file) {
        Ok(text) => text,
        // A catalog with no such set ships no icon.
        Err(_) => return Ok(None),
    };
    let set: Set = serde_json::from_str(&text)
        .map_err(|e| Error::msg(format!("cannot read {}: {e}", file.display())))?;
    Ok(set
        .images
        .into_iter()
        .filter(|image| image.filename.is_some())
        .max_by_key(|image| image_area(image.size.as_deref(), image.scale.as_deref()))
        .map(|image| dir.join(image.filename.unwrap_or_default())))
}

/// The framework of the `.xcframework` slice built for iOS on `arch`, as the
/// catalog's own Info.plist describes it: the directory to search for it and
/// its name.
fn xcframework_slice(path: &Path, arch: &str) -> Result<(PathBuf, String)> {
    let plist_path = path.join("Info.plist");
    let plist = plist::Value::from_file(&plist_path)
        .map_err(|e| Error::msg(format!("cannot read {}: {e}", plist_path.display())))?
        .into_dictionary()
        .ok_or_else(|| {
            Error::msg(format!(
                "{} is not a plist dictionary",
                plist_path.display()
            ))
        })?;
    // Xcode 16 renamed the list; a catalog written by an older one has the old key.
    let key = if plist.contains_key("AvailableLibraries") {
        "AvailableLibraries"
    } else {
        "libraries"
    };
    for value in plist.array(key).unwrap_or_default() {
        let Some(entry) = value.as_dictionary() else {
            continue;
        };
        let identifier = entry.str("LibraryIdentifier").unwrap_or_default();
        let platform = entry.str("SupportedPlatform").unwrap_or_default();
        // Device iOS only: the simulator and Mac Catalyst slices belong to other
        // builds, and the identifiers name them plainly.
        let device = (platform.is_empty()
            || platform.eq_ignore_ascii_case("ios")
            || identifier.contains("-ios"))
            && !identifier.contains("simulator")
            && !identifier.contains("maccatalyst");
        let has_arch = entry
            .array("SupportedArchitectures")
            .unwrap_or_default()
            .iter()
            .any(|a| a.as_string() == Some(arch));
        let Some(library) = entry.str("LibraryPath") else {
            continue;
        };
        if device && has_arch {
            let framework = path.join(library);
            let name = framework
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            return Ok((framework.parent().unwrap_or(path).to_path_buf(), name));
        }
    }
    Err(Error::msg(format!(
        "{} has no iOS slice for {arch}",
        path.display()
    )))
}

/// Everything one compile or link step reads.
struct Job<'a> {
    tools: &'a Tools,
    settings: &'a Settings,
    sdk: &'a SdkPaths,
    triple: String,
    arch: String,
    work: &'a Path,
}

impl Job<'_> {
    /// Compile one C-family source into its object file.
    fn compile(&self, source: &Source) -> Result<PathBuf> {
        let dir = self.work.join("Objects");
        std::fs::create_dir_all(&dir)?;
        let object = dir.join(object_name(&source.path));

        let mut cmd = Command::new(&self.tools.clang);
        cmd.env_remove("SDKROOT");
        cmd.arg("-target").arg(&self.triple);
        cmd.arg("-isysroot").arg(&self.sdk.sdk);
        cmd.arg("-c").arg(&source.path).arg("-o").arg(&object);
        // The C dialect is a C setting; ARC is only read by Objective-C, and
        // clang warns about it elsewhere.
        if matches!(source.kind, FileType::C | FileType::ObjC) {
            if let Some(standard) = self.settings.c_language_standard() {
                cmd.arg(format!("-std={standard}"));
            }
        }
        if matches!(source.kind, FileType::ObjC | FileType::ObjCxx) {
            cmd.arg(if self.settings.objc_arc() {
                "-fobjc-arc"
            } else {
                "-fno-objc-arc"
            });
        }
        for define in self.settings.c_defines() {
            cmd.arg("-D").arg(define);
        }
        for path in self.search(self.settings.header_search_paths()) {
            cmd.arg("-I").arg(path);
        }
        for path in &self.sdk.includes {
            cmd.arg("-I").arg(path);
        }
        if let Some(level) = c_optimization(self.settings.gcc_optimization().as_deref()) {
            cmd.arg(level);
        }
        if self.debug_info() {
            cmd.arg("-g");
        }
        for flag in self.settings.other_c_flags() {
            cmd.arg(flag);
        }
        tracing::debug!("compiling {}", source.path.display());
        run(&mut cmd, "clang")?;
        Ok(object)
    }

    /// Compile every Swift source as one module and link the binary, the objects
    /// and the libraries with it. One swiftc job is what makes a single-module
    /// app work: `@main` is found, and the objects the bridging header exposed
    /// are visible to it.
    fn link(
        &self,
        swift: &[PathBuf],
        objects: &[PathBuf],
        links: &[Link],
        binary: &Path,
    ) -> Result<()> {
        check_files(links)?;
        let mut cmd = Command::new(&self.tools.swiftc);
        cmd.env_remove("SDKROOT");
        cmd.arg("-sdk").arg(&self.sdk.sdk);
        cmd.arg("-target").arg(&self.triple);
        // The bundle's Swift resources, the way `--swift-sdk` hands them over.
        cmd.arg("-resource-dir").arg(&self.sdk.swift_resources);
        // The toolset's linker, by path: swiftc has no toolset support.
        cmd.arg("-tools-directory").arg(&self.sdk.tools_dir);
        cmd.arg("-use-ld=lld");
        if let Some(ld) = &self.sdk.linker {
            cmd.arg(format!("-ld-path={}", ld.display()));
        }
        cmd.arg("-Xcc")
            .arg("-isysroot")
            .arg("-Xcc")
            .arg(&self.sdk.sdk);
        for path in &self.sdk.includes {
            cmd.arg("-I").arg(path);
        }
        for path in &self.sdk.libraries {
            cmd.arg("-L").arg(path);
        }
        let version = self.settings.swift_version();
        cmd.arg("-swift-version").arg(language_version(&version));
        cmd.arg("-module-name")
            .arg(module_name(&self.settings.product_name()));
        cmd.arg("-wmo");
        // `main.swift` *is* the entry point when a target has one: passing
        // `-parse-as-library` forbids the top-level code in it. A target whose
        // entry is an `@main` type needs the flag, so it goes in without one.
        if !swift
            .iter()
            .any(|source| source.file_name().is_some_and(|name| name == "main.swift"))
        {
            cmd.arg("-parse-as-library");
        }
        if let Some(level) = self.settings.swift_optimization() {
            if !level.is_empty() {
                cmd.arg(level);
            }
        }
        if self.debug_info() {
            cmd.arg("-g");
        }
        if let Some(header) = self.settings.bridging_header() {
            cmd.arg("-import-objc-header").arg(header);
        }
        for condition in self.settings.swift_conditions() {
            cmd.arg("-D").arg(condition);
        }
        for path in self.search(self.settings.header_search_paths()) {
            cmd.arg("-I").arg(&path);
            cmd.arg("-Xcc").arg("-I").arg(&path);
        }
        for path in self.search(self.settings.framework_search_paths()) {
            cmd.arg("-F").arg(&path);
            cmd.arg("-Xcc").arg("-F").arg(&path);
        }
        for path in self.search(self.settings.library_search_paths()) {
            cmd.arg("-L").arg(path);
        }
        cmd.arg("-module-cache-path")
            .arg(self.work.join("ModuleCache"));
        for flag in self.settings.other_swift_flags() {
            cmd.arg(flag);
        }
        cmd.args(swift);
        cmd.args(objects);
        self.link_flags(links, &mut cmd)?;
        for path in self.settings.runpath_search_paths() {
            cmd.arg("-Xlinker").arg("-rpath").arg("-Xlinker").arg(path);
        }
        for flag in self.settings.other_ld_flags() {
            cmd.arg("-Xlinker").arg(flag);
        }
        cmd.arg("-o").arg(binary);
        tracing::debug!("linking {}", binary.display());
        run(&mut cmd, "swiftc")
    }

    /// What the frameworks phase links, as linker arguments.
    fn link_flags(&self, links: &[Link], cmd: &mut Command) -> Result<()> {
        for link in links {
            match link {
                Link::Framework { name, weak } => {
                    cmd.arg("-Xlinker")
                        .arg(if *weak {
                            "-weak_framework"
                        } else {
                            "-framework"
                        })
                        .arg("-Xlinker")
                        .arg(name);
                }
                // A library on disk is a linker input, by path.
                Link::StaticLibrary(path) | Link::Dylib(path) => {
                    cmd.arg(path);
                }
                Link::XcFramework(path) => {
                    let (dir, name) = xcframework_slice(path, &self.arch)?;
                    cmd.arg("-F").arg(dir);
                    cmd.arg("-Xlinker")
                        .arg("-framework")
                        .arg("-Xlinker")
                        .arg(name);
                }
            }
        }
        Ok(())
    }

    /// A search-path setting made absolute: Xcode reads a relative entry
    /// against `SRCROOT`.
    fn search(&self, words: Vec<String>) -> Vec<PathBuf> {
        words
            .into_iter()
            .map(|word| {
                let path = Path::new(&word);
                if path.is_absolute() {
                    path.to_path_buf()
                } else {
                    pbxproj::normalize(&self.settings.src_root().join(path))
                }
            })
            .collect()
    }

    /// Whether the build's debug info format wants symbols in the binary.
    fn debug_info(&self) -> bool {
        self.settings
            .debug_info_format()
            .is_some_and(|f| f.starts_with("dwarf"))
    }
}

/// Run one compiler and report its failure by name; diagnostics are its own.
fn run(cmd: &mut Command, what: &str) -> Result<()> {
    let status = cmd
        .status()
        .map_err(|e| Error::msg(format!("cannot run {what}: {e}")))?;
    if !status.success() {
        return Err(Error::msg(format!("{what} failed: {status}")));
    }
    Ok(())
}

/// A project links files its own prep step builds. Nothing compiles a missing
/// one, so a build that cannot find it says exactly what is missing.
fn check_files(links: &[Link]) -> Result<()> {
    let mut missing = Vec::new();
    for link in links {
        if let Link::StaticLibrary(path) | Link::Dylib(path) | Link::XcFramework(path) = link {
            if !path.is_file() {
                missing.push(path.display().to_string());
            }
        }
    }
    if missing.is_empty() {
        Ok(())
    } else {
        Err(Error::msg(format!(
            "linked files are missing: {}",
            missing.join(", ")
        )))
    }
}

fn file_names(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|p| {
            p.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Build a target: compile its sources, link its binary, assemble its bundle.
pub fn build(request: &Request) -> Result<Build> {
    let settings = &request.settings;
    let product = settings.product_name();
    if product.is_empty() {
        return Err(Error::msg(format!(
            "target {} declares no PRODUCT_NAME",
            request.target.name()
        )));
    }
    let defaults = app_defaults(settings)?;
    let executable = settings.executable_name();
    let archs = settings.archs();
    let mut warnings = Vec::new();
    if archs.len() > 1 {
        warnings.push(format!(
            "{} names {} architectures; building {} alone, the way a device build ships",
            request.target.name(),
            archs.join(", "),
            archs[0]
        ));
    }
    let arch = archs.first().cloned().unwrap_or_else(|| "arm64".to_owned());
    let triple = triple(&arch, &settings.deployment_target());
    let build_dir = request
        .out_dir
        .join(settings.configuration().to_ascii_lowercase());
    let work = build_dir.join("Intermediates");
    std::fs::create_dir_all(&work)?;

    let job = Job {
        tools: request.tools,
        settings,
        sdk: request.sdk,
        triple,
        arch,
        work: &work,
    };

    // One clang job per C-family source; the Swift sources compile and link in
    // one swiftc job.
    let mut swift = Vec::new();
    let mut metal = Vec::new();
    let mut objects = Vec::new();
    for source in request.target.sources(settings) {
        match source.kind {
            FileType::Swift => swift.push(source.path),
            FileType::Metal => metal.push(source.path),
            _ => objects.push(job.compile(&source)?),
        }
    }
    if !metal.is_empty() {
        warnings.push(format!(
            "no Metal compiler on Linux: not compiled: {}",
            file_names(&metal)
        ));
    }
    for script in request.target.scripts() {
        warnings.push(format!("script phase `{}` was not run", script.name));
    }

    let binary = work.join(&executable);
    job.link(&swift, &objects, &request.target.links(settings), &binary)?;

    // Resources. An asset catalog cannot be compiled here, so its app icon is
    // taken out as a PNG and the catalog itself is left out of the bundle.
    let mut resources: Vec<PathBuf> = Vec::new();
    let mut icon = None;
    for resource in request.target.resources(settings) {
        match resource.kind {
            FileType::AssetCatalog => {
                if icon.is_none() {
                    if let Some(name) = settings.app_icon_name() {
                        icon = app_icon(&resource.path, &name)?;
                    }
                }
                warnings.push(format!(
                    "{} is not compiled: there is no actool on Linux",
                    resource.path.display()
                ));
            }
            // A product reference is a build's output, not an input.
            FileType::Product => {}
            _ => resources.push(resource.path),
        }
    }
    let icon_file = match &icon {
        Some(path) => {
            let file = work.join("AppIcon.png");
            std::fs::copy(path, &file)?;
            resources.push(file);
            Some("AppIcon.png")
        }
        None => None,
    };

    let info = AppInfo {
        bundle_id: &defaults.bundle_id,
        name: &product,
        executable: &executable,
        version: &defaults.version,
        build: &defaults.build,
        min_os: &defaults.min_os,
        icon: icon_file,
    };
    let app = pack::assemble_app(&build_dir, &product, &binary, &info, &resources, &[], &[])?;

    // The project's own Info.plist, expanded and completed: it carries the keys
    // a generated plist would not know about.
    let icon_name = settings
        .app_icon_name()
        .zip(icon.as_deref())
        .map(|(n, _)| n);
    let plist = app_info_plist(settings, icon_name.as_deref(), icon_file)?;
    Value::Dictionary(plist).to_file_xml(app.dir.join("Info.plist"))?;

    // Signing reads the entitlements from the bundle, under the name Xcode uses.
    if let Some(path) = settings.entitlements() {
        std::fs::copy(&path, app.dir.join(format!("{executable}.entitlements")))
            .map_err(|e| Error::msg(format!("cannot read entitlements {}: {e}", path.display())))?;
    }

    Ok(Build { app, warnings })
}

/// The app keys an Info.plist gains from the build settings.
struct AppDefaults {
    bundle_id: String,
    executable: String,
    name: String,
    version: String,
    build: String,
    min_os: String,
    device_family: Vec<u32>,
}

fn app_defaults(settings: &Settings) -> Result<AppDefaults> {
    Ok(AppDefaults {
        bundle_id: settings
            .bundle_id()
            .ok_or_else(|| Error::msg("the target declares no PRODUCT_BUNDLE_IDENTIFIER"))?,
        executable: settings.executable_name(),
        name: settings.product_name(),
        version: settings
            .marketing_version()
            .unwrap_or_else(|| "1.0".to_owned()),
        build: settings
            .current_project_version()
            .unwrap_or_else(pack::build_number),
        min_os: settings.deployment_target(),
        device_family: settings
            .targeted_device_family()
            .iter()
            .flat_map(|word| word.split(','))
            .filter_map(|value| value.trim().parse().ok())
            .collect(),
    })
}

/// The bundle's Info.plist: the project's own plist with its `$(VAR)` settings
/// expanded, and the keys an iOS app needs filled in where the project left
/// them out. A project that generates its Info.plist starts from nothing.
pub fn app_info_plist(
    settings: &Settings,
    icon: Option<&str>,
    icon_file: Option<&str>,
) -> Result<Dictionary> {
    let mut plist = match settings.info_plist() {
        Some(path) => plist::Value::from_file(&path)
            .map_err(|e| Error::msg(format!("cannot read {}: {e}", path.display())))?
            .into_dictionary()
            .ok_or_else(|| Error::msg(format!("{} is not a plist dictionary", path.display())))?,
        None => Dictionary::new(),
    };
    expand_values(&mut plist, &|text| settings.expand(text, 0));
    let defaults = app_defaults(settings)?;
    fill_app_defaults(&mut plist, &defaults, icon, icon_file);
    pack::fill_ios_defaults(
        &mut plist,
        &defaults.bundle_id,
        &defaults.executable,
        &defaults.min_os,
        &defaults.build,
        "APPL",
    );
    Ok(plist)
}

/// Expand `$(VAR)` settings through every string of a plist, the way Xcode's
/// Info.plist processing does.
fn expand_values(d: &mut Dictionary, expand: &dyn Fn(&str) -> String) {
    for (_, value) in d.iter_mut() {
        expand_value(value, expand);
    }
}

fn expand_value(value: &mut Value, expand: &dyn Fn(&str) -> String) {
    match value {
        Value::String(text) => {
            let expanded = expand(text);
            *text = expanded;
        }
        Value::Array(items) => {
            for item in items {
                expand_value(item, expand);
            }
        }
        Value::Dictionary(inner) => {
            for (_, item) in inner.iter_mut() {
                expand_value(item, expand);
            }
        }
        _ => {}
    }
}

/// Fill in what an iOS app bundle needs, leaving every key the project's own
/// plist set.
fn fill_app_defaults(
    d: &mut Dictionary,
    defaults: &AppDefaults,
    icon: Option<&str>,
    icon_file: Option<&str>,
) {
    set(d, "CFBundleExecutable", &defaults.executable);
    set(d, "CFBundleIdentifier", &defaults.bundle_id);
    // An app is named for its product, not for the executable's spelling.
    set(d, "CFBundleName", &defaults.name);
    set(d, "CFBundleDisplayName", &defaults.name);
    set(d, "CFBundleShortVersionString", &defaults.version);
    set(d, "CFBundleVersion", &defaults.build);
    set(d, "MinimumOSVersion", &defaults.min_os);
    if !defaults.device_family.is_empty() && !d.contains_key("UIDeviceFamily") {
        d.insert(
            "UIDeviceFamily".to_owned(),
            Value::from(
                defaults
                    .device_family
                    .iter()
                    .map(|family| Value::from(*family as i64))
                    .collect::<Vec<_>>(),
            ),
        );
    }
    // Required since iOS 14: an app with no launch screen is killed at boot.
    if !d.contains_key("UILaunchScreen") {
        d.insert("UILaunchScreen".to_owned(), dict_with(|_| {}));
    }
    if let (Some(name), Some(file)) = (icon, icon_file) {
        pack::icon_keys(d, name, file);
    }
}

fn set(d: &mut Dictionary, key: &str, value: &str) {
    if !d.contains_key(key) {
        d.insert(key.to_owned(), Value::from(value));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plistx::dict_of;

    #[test]
    fn triples_name_the_platform_and_deployment_target() {
        assert_eq!(triple("arm64", "17.0"), "arm64-apple-ios17.0");
    }

    #[test]
    fn language_versions_drop_a_lone_minor() {
        assert_eq!(language_version("5.0"), "5");
        assert_eq!(language_version("6.0"), "6");
        assert_eq!(language_version("4.2"), "4.2");
        assert_eq!(language_version("5"), "5");
        assert_eq!(language_version(""), "");
    }

    #[test]
    fn module_names_are_identifiers() {
        assert_eq!(module_name("NetDisplay"), "NetDisplay");
        assert_eq!(module_name("My App"), "My_App");
        assert_eq!(module_name("2048"), "_2048");
        assert_eq!(module_name("@"), "_");
    }

    #[test]
    fn object_names_keep_same_stem_sources_apart() {
        let a = object_name(Path::new("/app/a/util.c"));
        let b = object_name(Path::new("/app/b/util.c"));
        assert!(a.starts_with("util-"));
        assert!(a.ends_with(".o"));
        assert_ne!(a, b);
        assert_eq!(a, object_name(Path::new("/app/a/util.c")));
    }

    #[test]
    fn gcc_levels_become_clang_flags() {
        assert_eq!(c_optimization(Some("0")).as_deref(), Some("-O0"));
        assert_eq!(c_optimization(Some("s")).as_deref(), Some("-Os"));
        assert_eq!(c_optimization(Some("fast")).as_deref(), Some("-Ofast"));
        assert_eq!(c_optimization(Some("")), None);
        assert_eq!(c_optimization(None), None);
    }

    #[test]
    fn the_largest_icon_wins() {
        let root = tempfile::tempdir().unwrap();
        let catalog = root.path().join("Assets.xcassets");
        let set = catalog.join("AppIcon.appiconset");
        std::fs::create_dir_all(&set).unwrap();
        std::fs::write(
            set.join("Contents.json"),
            r#"{"images":[
                {"filename":"small.png","size":"29x29","scale":"3x"},
                {"filename":"big.png","size":"1024x1024","scale":"1x"}
            ]}"#,
        )
        .unwrap();
        assert_eq!(
            app_icon(&catalog, "AppIcon").unwrap(),
            Some(set.join("big.png"))
        );
        // A catalog without the named set ships no icon.
        assert_eq!(app_icon(&catalog, "Other").unwrap(), None);
    }

    #[test]
    fn image_areas_count_the_scale() {
        assert_eq!(image_area(Some("1024x1024"), Some("1x")), 1024 * 1024);
        assert_eq!(image_area(Some("512x512"), Some("2x")), 1024 * 1024);
        assert_eq!(image_area(Some("29x29"), Some("3x")), 29 * 29 * 9);
        assert_eq!(image_area(None, None), 0);
    }

    #[test]
    fn plist_expansion_reaches_every_string() {
        let mut d = dict_of(|d| {
            d.insert("CFBundleExecutable".to_owned(), Value::from("$(EXE)"));
            d.insert(
                "List".to_owned(),
                Value::from(vec![Value::from("$(EXE)"), Value::from("plain")]),
            );
            d.insert(
                "Nested".to_owned(),
                dict_with(|n| {
                    n.insert("Key".to_owned(), Value::from("$(EXE)!"));
                }),
            );
        });
        expand_values(&mut d, &|text| text.replace("$(EXE)", "NetDisplay"));
        assert_eq!(d.str("CFBundleExecutable"), Some("NetDisplay"));
        assert_eq!(d.array("List").unwrap()[1].as_string(), Some("plain"));
        assert_eq!(d.dict("Nested").unwrap().str("Key"), Some("NetDisplay!"));
    }

    #[test]
    fn app_defaults_fill_what_the_plist_left_out() {
        let mut d = Dictionary::new();
        d.insert("CFBundleExecutable".to_owned(), Value::from("TheApp"));
        let defaults = AppDefaults {
            bundle_id: "dev.xtool.app".to_owned(),
            executable: "App".to_owned(),
            name: "My App".to_owned(),
            version: "1.2".to_owned(),
            build: "7".to_owned(),
            min_os: "17.0".to_owned(),
            device_family: vec![1],
        };
        fill_app_defaults(&mut d, &defaults, Some("AppIcon"), Some("AppIcon.png"));
        // The plist's own value wins.
        assert_eq!(d.str("CFBundleExecutable"), Some("TheApp"));
        assert_eq!(d.str("CFBundleIdentifier"), Some("dev.xtool.app"));
        assert_eq!(d.str("CFBundleName"), Some("My App"));
        assert_eq!(d.str("CFBundleShortVersionString"), Some("1.2"));
        assert_eq!(d.int("CFBundleVersion"), None);
        assert_eq!(d.str("CFBundleVersion"), Some("7"));
        assert_eq!(d.str("MinimumOSVersion"), Some("17.0"));
        assert_eq!(d.array("UIDeviceFamily").unwrap().len(), 1);
        assert!(d.contains_key("UILaunchScreen"));
        assert_eq!(d.str("CFBundleIconName"), Some("AppIcon"));
        let icons = d.dict("CFBundleIcons").unwrap();
        let primary = icons.dict("CFBundlePrimaryIcon").unwrap();
        assert_eq!(primary.array("CFBundleIconFiles").unwrap().len(), 1);
    }

    #[test]
    fn xcframework_slices_pick_the_device_architecture() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("Foo.xcframework");
        std::fs::create_dir_all(&path).unwrap();
        plist::Value::from(Dictionary::from_iter([(
            "AvailableLibraries".to_owned(),
            Value::from(vec![
                dict_with(|d| {
                    d.insert(
                        "LibraryIdentifier".to_owned(),
                        Value::from("ios-arm64_x86_64-simulator"),
                    );
                    d.insert("LibraryPath".to_owned(), Value::from("Foo.framework"));
                    d.insert("SupportedPlatform".to_owned(), Value::from("iOS"));
                    d.insert(
                        "SupportedArchitectures".to_owned(),
                        Value::from(vec![Value::from("arm64"), Value::from("x86_64")]),
                    );
                }),
                dict_with(|d| {
                    d.insert("LibraryIdentifier".to_owned(), Value::from("ios-arm64"));
                    d.insert("LibraryPath".to_owned(), Value::from("Foo.framework"));
                    d.insert("SupportedPlatform".to_owned(), Value::from("iOS"));
                    d.insert(
                        "SupportedArchitectures".to_owned(),
                        Value::from(vec![Value::from("arm64")]),
                    );
                }),
            ]),
        )]))
        .to_file_xml(path.join("Info.plist"))
        .unwrap();

        let (dir, name) = xcframework_slice(&path, "arm64").unwrap();
        assert_eq!(dir, path);
        assert_eq!(name, "Foo");
        assert!(xcframework_slice(&path, "x86_64").is_err());
    }
}
