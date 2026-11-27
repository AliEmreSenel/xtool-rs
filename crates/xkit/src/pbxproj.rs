//! Reading a real Xcode project: the object graph in `project.pbxproj`, its
//! targets, build phases, files and the build settings a build runs on.
//!
//! [`Project::open`] parses the OpenStep file ([`crate::openstep`]) and keeps
//! the object table the way the file holds it, keyed by object id. The
//! accessors walk the graph the way Xcode does: a target owns build phases, a
//! phase owns build files, a build file points at a file reference, and a file
//! reference resolves to disk through its source tree — `SOURCE_ROOT`,
//! `SDKROOT`, `BUILT_PRODUCTS_DIR`, `DEVELOPER_DIR` — or through the group
//! chain for `<group>` relative paths.
//!
//! [`Target::settings`] merges the settings layers the way Xcode's build
//! system does: project settings, then the configuration's xcconfig, then the
//! target's own settings, with `$(inherited)` pulling a layer's value into the
//! one above it and `$(VAR)` expanding against the result. A layer that repeats
//! its own name asks for the same thing `$(inherited)` does, and is merged so.
//!
//! A `PBXFileSystemSynchronizedRootGroup` (Xcode 16 folder references) is
//! modelled for the sources and resources phases: a synced
//! folder compiles as a whole, and its exception sets remove paths from a
//! synced target's membership and add them for a target the folder is not
//! synced into ([`Target::sources`], [`Target::resources`]). Resource packages
//! stay intact, and localized resources retain their locale directories.

use std::collections::{BTreeMap, HashMap};
use std::path::{Component, Path, PathBuf};

use plist::{Dictionary, Value};

use crate::plistx::DictExt;
use crate::{Error, Result};

/// The product type of an iOS app target.
pub const APP_PRODUCT_TYPE: &str = "com.apple.product-type.application";

/// A parsed `.xcodeproj`.
pub struct Project {
    /// The `project.pbxproj` file itself.
    path: PathBuf,
    /// The `.xcodeproj` directory.
    project_dir: PathBuf,
    /// `SRCROOT`: the directory holding the `.xcodeproj`.
    src_root: PathBuf,
    /// The project name: the `.xcodeproj` stem.
    name: String,
    /// The object table, keyed by object id.
    objects: Dictionary,
    /// The `PBXProject` root object.
    root: Dictionary,
    /// Child object id to parent group id, for resolving `<group>` paths.
    parents: HashMap<String, String>,
}

impl Project {
    /// Open a `.xcodeproj` directory, a `project.pbxproj` file, or any
    /// pbxproj file by path.
    pub fn open(path: &Path) -> Result<Project> {
        let file = if path.is_dir() {
            path.join("project.pbxproj")
        } else {
            path.to_path_buf()
        };
        let file = file
            .canonicalize()
            .map_err(|e| Error::msg(format!("cannot read {}: {e}", file.display())))?;
        let text = std::fs::read_to_string(&file)
            .map_err(|e| Error::msg(format!("cannot read {}: {e}", file.display())))?;
        Self::parse(&text, &file)
    }

    /// The first `.xcodeproj` directory inside `dir`, which is what commands
    /// run from a project root use when no path is given.
    pub fn discover(dir: &Path) -> Result<PathBuf> {
        let mut projects = std::fs::read_dir(dir)
            .map_err(|e| Error::msg(format!("cannot read {}: {e}", dir.display())))?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir() && p.extension().is_some_and(|x| x == "xcodeproj"))
            .collect::<Vec<_>>();
        projects.sort();
        projects.into_iter().next().ok_or_else(|| {
            Error::msg(format!(
                "no .xcodeproj in {}; pass the path to one",
                dir.display()
            ))
        })
    }

    /// Parse pbxproj text located at `file`, which gives the project its name
    /// and its `SRCROOT`.
    pub fn parse(text: &str, file: &Path) -> Result<Project> {
        let value = crate::openstep::parse_project(text)?;
        let root = value
            .as_dictionary()
            .ok_or_else(|| Error::msg(format!("{} is not a pbxproj", file.display())))?;
        let objects = root
            .dict("objects")
            .ok_or_else(|| Error::msg(format!("{} has no objects", file.display())))?
            .clone();
        let root_id = root
            .str("rootObject")
            .ok_or_else(|| Error::msg(format!("{} has no rootObject", file.display())))?;
        let root_object = objects
            .dict(root_id)
            .ok_or_else(|| Error::msg(format!("rootObject {root_id} is missing")))?
            .clone();

        let project_dir = file.parent().unwrap_or(Path::new(".")).to_path_buf();
        let is_bundle = project_dir.extension().is_some_and(|x| x == "xcodeproj");
        // A `.xcodeproj` is named by the bundle; a bare pbxproj file names
        // itself, which is what test fixtures and extracted copies do.
        let name = match is_bundle {
            true => project_dir
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            false => file
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
        };
        // `SRCROOT` is the directory holding the `.xcodeproj`; `projectRoot`,
        // when a project sets it, hangs it off that directory.
        let src_root = if is_bundle {
            let parent = project_dir.parent().unwrap_or(Path::new(".")).to_path_buf();
            match root_object.str("projectRoot") {
                Some(root) if !root.is_empty() => parent.join(root),
                _ => parent,
            }
        } else {
            project_dir.clone()
        };

        let mut parents = HashMap::new();
        for (id, object) in &objects {
            let Some(object) = object.as_dictionary() else {
                continue;
            };
            if !is_group(object.str("isa").unwrap_or_default()) {
                continue;
            }
            for child in object.array("children").unwrap_or_default() {
                if let Some(child) = child.as_string() {
                    parents.insert(child.to_owned(), id.clone());
                }
            }
        }

        Ok(Project {
            path: file.to_path_buf(),
            project_dir,
            src_root: normalize(&src_root),
            name,
            objects,
            root: root_object,
            parents,
        })
    }

    /// The pbxproj file this was read from.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The `.xcodeproj` directory.
    pub fn project_dir(&self) -> &Path {
        &self.project_dir
    }

    /// Xcode's `PROJECT_DIR`: the directory *containing* the project file. A
    /// `.xcodeproj` is a bundle the project sits beside, so a phase reading
    /// `${PROJECT_DIR}/${INFOPLIST_FILE}` reads the source tree, not a path
    /// inside the bundle. A bare `.pbxproj` is its own directory's file.
    pub fn project_parent(&self) -> &Path {
        match self
            .project_dir
            .extension()
            .is_some_and(|x| x == "xcodeproj")
        {
            true => self.project_dir.parent().unwrap_or(&self.project_dir),
            false => &self.project_dir,
        }
    }

    /// `SRCROOT`.
    pub fn src_root(&self) -> &Path {
        &self.src_root
    }

    /// The project name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// One object by id.
    pub fn object(&self, id: &str) -> Option<&Dictionary> {
        self.objects.dict(id)
    }

    /// The targets, in declaration order.
    pub fn targets(&self) -> Vec<Target<'_>> {
        self.root
            .array("targets")
            .unwrap_or_default()
            .iter()
            .filter_map(|id| id.as_string())
            .filter_map(|id| {
                self.object(id).map(|dict| Target {
                    id: id.to_owned(),
                    dict,
                    project: self,
                })
            })
            .collect()
    }

    pub fn target(&self, name: &str) -> Option<Target<'_>> {
        self.targets().into_iter().find(|t| t.name() == name)
    }

    /// The app target: the first target that builds an app, else the first.
    pub fn app_target(&self) -> Result<Target<'_>> {
        let targets = self.targets();
        targets
            .iter()
            .find(|t| t.is_app())
            .cloned()
            .or_else(|| targets.first().cloned())
            .ok_or_else(|| Error::msg(format!("{} has no targets", self.name)))
    }

    /// The project's own configuration names.
    pub fn configuration_names(&self) -> Vec<String> {
        configuration_list(&self.objects, self.root.str("buildConfigurationList"))
            .iter()
            .filter_map(|c| c.str("name").map(str::to_owned))
            .collect()
    }

    /// The configuration a build uses when none is asked for.
    pub fn default_configuration(&self) -> Option<String> {
        default_configuration_name(&self.objects, self.root.str("buildConfigurationList"))
    }

    /// The scheme names, from the shared and user `xcschemes` directories.
    pub fn schemes(&self) -> Vec<String> {
        let mut names = Vec::new();
        for dir in ["xcshareddata/xcschemes", "xcuserdata"] {
            collect_schemes(&self.project_dir.join(dir), &mut names);
        }
        names.sort();
        names.dedup();
        names
    }

    /// Every header the project references, resolved to a file on disk.
    ///
    /// A source includes a header of its own project by its bare name -
    /// libarchive includes `config.h`, which no search path of the target that
    /// compiles it names - because Xcode answers the name from a headermap of
    /// the project's files. A build reads this list to answer them the same.
    pub fn headers(&self) -> Vec<PathBuf> {
        let locator = self.locator(None, None, None);
        let mut headers: Vec<PathBuf> = self
            .objects
            .iter()
            .filter_map(|(id, value)| {
                let dict = value.as_dictionary()?;
                (dict.str("isa")? == "PBXFileReference").then_some(FileReference {
                    id: id.clone(),
                    dict,
                    project: self,
                })
            })
            .filter(|file| file.file_type() == FileType::Header)
            .filter_map(|file| file.resolve(&locator))
            .filter(|path| path.is_file())
            .collect();
        // Xcode 16's synchronized folders reference their files by being
        // folders: every header under one is the project's, and the headermap
        // answers it the same - SignalServiceKit's TSQuotedMessage.m imports
        // `OWSPaymentMessage.h` from another folder of its tree.
        for (id, value) in self.objects.iter() {
            let Some(group) = value.as_dictionary() else {
                continue;
            };
            if group.str("isa") != Some("PBXFileSystemSynchronizedRootGroup") {
                continue;
            }
            let folder = FileReference {
                id: id.clone(),
                dict: group,
                project: self,
            };
            let Some(root) = folder.resolve(&locator) else {
                continue;
            };
            let explicit: Vec<PathBuf> = strings(group, "explicitFolders")
                .into_iter()
                .map(|path| root.join(path))
                .collect();
            headers.extend(
                synchronized_paths(&root, &[], &explicit)
                    .into_iter()
                    .filter(|path| {
                        FileType::from_pbx(None, &path.to_string_lossy()) == FileType::Header
                    }),
            );
        }
        headers.sort();
        headers.dedup();
        headers
    }

    /// Path components of the groups above `id`, outermost first. A group's
    /// `path` is on disk; its `name` is display-only, so only `path` joins.
    fn group_chain(&self, id: &str) -> Vec<String> {
        let mut chain = Vec::new();
        let mut variant: Option<String> = None;
        let mut current = id.to_owned();
        // Every group in the chain contributes, including the outermost one,
        // whose source tree decides where the chain starts.
        while let Some(parent_id) = self.parents.get(&current) {
            let Some(group) = self.object(parent_id) else {
                break;
            };
            // A variant group's `path` names the resource, not a directory:
            // its files live off the group's parent, each in a locale's
            // `.lproj` directory, which the child's own path carries. Where
            // the path names a directory on disk it is the group's place on
            // disk - one app's Localizable.strings stands in "Supporting
            // Files", its children carrying only the locale's part - and
            // joins the chain as the innermost directory.
            if group.str("isa") == Some("PBXVariantGroup") {
                if variant.is_none() {
                    variant = group.str("path").map(str::to_owned);
                }
            } else if let Some(path) = group.str("path") {
                chain.push(path.to_owned());
            }
            if group.str("sourceTree") != Some("<group>") {
                break;
            }
            current = parent_id.clone();
        }
        chain.reverse();
        if let Some(path) = variant {
            let mut dir = self.src_root.clone();
            for part in &chain {
                dir.push(part);
            }
            dir.push(&path);
            if dir.is_dir() {
                chain.push(path);
            }
        }
        chain
    }

    /// SRCROOT with the path components of the groups above `id` appended.
    fn group_base(&self, id: &str) -> PathBuf {
        let mut base = self.src_root.clone();
        for part in self.group_chain(id) {
            base.push(part);
        }
        base
    }

    fn locator<'p>(
        &'p self,
        sdk_root: Option<&'p Path>,
        built_products: Option<&'p Path>,
        developer_dir: Option<&'p Path>,
    ) -> Locator<'p> {
        Locator {
            project: self,
            sdk_root,
            built_products,
            developer_dir,
        }
    }

    /// One target by its object id.
    pub fn target_by_id(&self, id: &str) -> Option<Target<'_>> {
        let dict = self.object(id)?;
        matches!(
            dict.str("isa").unwrap_or_default(),
            "PBXNativeTarget" | "PBXLegacyTarget" | "PBXAggregateTarget"
        )
        .then(|| Target {
            id: id.to_owned(),
            dict,
            project: self,
        })
    }

    /// One package reference by its object id.
    pub fn package_reference(&self, id: &str) -> Option<PackageReference<'_>> {
        let dict = self.object(id)?;
        matches!(
            dict.str("isa").unwrap_or_default(),
            "XCRemoteSwiftPackageReference" | "XCLocalSwiftPackageReference"
        )
        .then(|| PackageReference {
            id: id.to_owned(),
            dict,
        })
    }

    /// The packages the project references, in declaration order. A frameworks
    /// entry that names a product and no package is matched to one of these
    /// by name.
    pub fn package_references(&self) -> Vec<PackageReference<'_>> {
        self.root
            .array("packageReferences")
            .unwrap_or_default()
            .iter()
            .filter_map(|id| id.as_string())
            .filter_map(|id| self.package_reference(id))
            .collect()
    }

    /// One package product dependency by its object id.
    pub fn product_dependency(&self, id: &str) -> Option<ProductDependency<'_>> {
        let dict = self.object(id)?;
        (dict.str("isa")? == "XCSwiftPackageProductDependency").then(|| ProductDependency {
            id: id.to_owned(),
            dict,
            project: self,
        })
    }

    /// What a `PBXTargetDependency` points at. A container portal naming the
    /// project itself refers to a target here; one naming a nested
    /// `.xcodeproj` refers to a target of that project.
    fn dependency_of(&self, dependency: &Dictionary) -> Option<Dependency> {
        let proxy = dependency
            .str("targetProxy")
            .and_then(|id| self.object(id))?;
        let portal_id = proxy.str("containerPortal")?;
        let portal = self.object(portal_id)?;
        if portal.str("isa") != Some("PBXFileReference") {
            return dependency
                .str("target")
                .map(|id| Dependency::Target(id.to_owned()));
        }
        let file = FileReference {
            id: portal_id.to_owned(),
            dict: portal,
            project: self,
        };
        let project = file.resolve(&self.locator(None, None, None))?;
        let target = dependency
            .str("name")
            .or_else(|| proxy.str("remoteInfo"))
            .unwrap_or_default();
        Some(Dependency::Project {
            project,
            target: target.to_owned(),
        })
    }
}

/// A target dependency: a target of the same project, or a target of a nested
/// `.xcodeproj` the project references.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Dependency {
    /// Another target of this project, by object id.
    Target(String),
    /// A target of a sub-project: the `.xcodeproj` on disk and the target name.
    Project { project: PathBuf, target: String },
}

fn is_group(isa: &str) -> bool {
    matches!(
        isa,
        "PBXGroup" | "PBXVariantGroup" | "XCVersionGroup" | "PBXFileSystemSynchronizedRootGroup"
    )
}

fn collect_schemes(dir: &Path, out: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_schemes(&path, out);
        } else if path.extension().is_some_and(|x| x == "xcscheme") {
            if let Some(name) = path.file_stem() {
                out.push(name.to_string_lossy().into_owned());
            }
        }
    }
}

fn configuration_list(objects: &Dictionary, list_id: Option<&str>) -> Vec<Dictionary> {
    let Some(list) = list_id.and_then(|id| objects.dict(id)) else {
        return Vec::new();
    };
    list.array("buildConfigurations")
        .unwrap_or_default()
        .iter()
        .filter_map(|id| id.as_string())
        .filter_map(|id| objects.dict(id))
        .cloned()
        .collect()
}

fn default_configuration_name(objects: &Dictionary, list_id: Option<&str>) -> Option<String> {
    let list = list_id.and_then(|id| objects.dict(id))?;
    list.str("defaultConfigurationName")
        .map(str::to_owned)
        .or_else(|| {
            list.array("buildConfigurations")?
                .first()
                .and_then(|id| id.as_string())
                .and_then(|id| objects.dict(id))
                .and_then(|c| c.str("name"))
                .map(str::to_owned)
        })
}

/// What file references resolve against.
pub struct Locator<'a> {
    pub project: &'a Project,
    /// The SDK directory `SDKROOT` file references resolve against.
    pub sdk_root: Option<&'a Path>,
    /// The directory `BUILT_PRODUCTS_DIR` references resolve against.
    pub built_products: Option<&'a Path>,
    /// `DEVELOPER_DIR`: what a reference into the developer directory resolves
    /// against. One app's MIG definitions live in the macOS SDK, which is where a
    /// build rule goes to read them.
    pub developer_dir: Option<&'a Path>,
}

/// One build setting layer: a project, target or xcconfig dictionary.
fn settings_of(config: Option<&Dictionary>) -> Dictionary {
    config
        .and_then(|c| c.dict("buildSettings"))
        .cloned()
        .unwrap_or_default()
}

/// The configuration named `name` in a list, falling back to the list's own
/// default. A project that has no configuration of the requested name —
/// one large app names its shipping configuration `App Store Release` and has no
/// `Release` at all — runs the default the list declares, not its first
/// entry. Reading the first entry builds the app as Debug: `-D DEBUG`,
/// `-Onone`, and every `$(CONFIGURATION)` path pointing at the Debug tree.
fn pick_configuration<'a>(
    list: &'a [Dictionary],
    name: Option<&str>,
    default: Option<&str>,
) -> Option<&'a Dictionary> {
    list.iter()
        .find(|c| name.is_some_and(|n| c.str("name") == Some(n)))
        .or_else(|| {
            list.iter()
                .find(|c| default.is_some_and(|n| c.str("name") == Some(n)))
        })
        .or_else(|| list.first())
}

/// A target: its phases, its files and its settings.
#[derive(Clone)]
pub struct Target<'a> {
    id: String,
    dict: &'a Dictionary,
    project: &'a Project,
}

impl<'a> Target<'a> {
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The project this target belongs to, which resolves its dependencies.
    pub fn project(&self) -> &'a Project {
        self.project
    }

    pub fn name(&self) -> &str {
        self.dict
            .str("name")
            .or_else(|| self.dict.str("productName"))
            .unwrap_or_default()
    }

    /// The `com.apple.product-type.…` identifier.
    pub fn product_type(&self) -> &str {
        self.dict.str("productType").unwrap_or_default()
    }

    pub fn is_app(&self) -> bool {
        self.product_type() == APP_PRODUCT_TYPE
    }

    /// `productName`: what the product is called, before `PRODUCT_NAME`.
    pub fn product_name(&self) -> &str {
        self.dict.str("productName").unwrap_or_else(|| self.name())
    }

    /// The product file name from the product reference, e.g. `NetDisplay.app`.
    pub fn product_file_name(&self) -> Option<String> {
        let id = self.dict.str("productReference")?;
        self.project
            .object(id)
            .and_then(|f| f.str("path"))
            .map(str::to_owned)
    }

    /// The build phases, in build order.
    pub fn phases(&self) -> Vec<Phase<'a>> {
        self.dict
            .array("buildPhases")
            .unwrap_or_default()
            .iter()
            .filter_map(|id| id.as_string())
            .filter_map(|id| self.project.object(id))
            .map(|phase| Phase::new(phase, self.project))
            .collect()
    }

    pub fn phase(&self, kind: PhaseKind) -> Option<Phase<'a>> {
        self.phases().into_iter().find(|p| p.kind() == Some(kind))
    }

    pub fn configuration_names(&self) -> Vec<String> {
        configuration_list(
            &self.project.objects,
            self.dict.str("buildConfigurationList"),
        )
        .iter()
        .filter_map(|c| c.str("name").map(str::to_owned))
        .collect()
    }

    pub fn default_configuration(&self) -> Option<String> {
        default_configuration_name(
            &self.project.objects,
            self.dict.str("buildConfigurationList"),
        )
    }

    /// What this target depends on: targets of the same project and targets of
    /// nested `.xcodeproj` files.
    pub fn dependencies(&self) -> Vec<Dependency> {
        self.dict
            .array("dependencies")
            .unwrap_or_default()
            .iter()
            .filter_map(|id| id.as_string())
            .filter_map(|id| self.project.object(id))
            .filter_map(|dependency| self.project.dependency_of(dependency))
            .collect()
    }

    /// The names of the targets this one depends on.
    pub fn dependency_names(&self) -> Vec<String> {
        self.dependencies()
            .into_iter()
            .filter_map(|dependency| match dependency {
                Dependency::Target(id) => {
                    self.project.target_by_id(&id).map(|t| t.name().to_owned())
                }
                Dependency::Project { target, .. } => Some(target),
            })
            .collect()
    }

    /// The package products this target imports: the ones it declares, plus
    /// the ones its frameworks phase links. One app target declares no
    /// `packageProductDependencies` at all — Xcode keeps its products as
    /// `productRef`s on the frameworks entries — so reading the declared array
    /// alone leaves the build with no package to open and nothing to import.
    pub fn product_dependencies(&self) -> Vec<ProductDependency<'a>> {
        let mut products: Vec<ProductDependency<'a>> = self
            .dict
            .array("packageProductDependencies")
            .unwrap_or_default()
            .iter()
            .filter_map(|id| id.as_string())
            .filter_map(|id| self.project.product_dependency(id))
            .collect();
        if let Some(phase) = self.phase(PhaseKind::Frameworks) {
            for build_file in phase.files() {
                if build_file.file_ref().is_some() {
                    continue;
                }
                let Some(product) = build_file.product_ref() else {
                    continue;
                };
                if !products.iter().any(|p| p.id() == product.id()) {
                    products.push(product);
                }
            }
        }
        products
    }

    /// What this target builds, and how.
    pub fn kind(&self) -> TargetKind {
        use TargetKind::*;
        match self.dict.str("isa").unwrap_or_default() {
            "PBXLegacyTarget" => return Legacy,
            "PBXAggregateTarget" => return Aggregate,
            _ => {}
        }
        match self.product_type() {
            APP_PRODUCT_TYPE => App,
            "com.apple.product-type.app-extension"
            // An ExtensionKit extension is the new form of an app extension:
            // built the same way, shipped under the bundle's `Extensions`.
            | "com.apple.product-type.extensionkit-extension" => AppExtension,
            "com.apple.product-type.library.static" => StaticLibrary,
            // A framework is a dynamic library in a bundle: compiled, linked
            // as a dylib, and assembled so `-framework` and `import` read it.
            "com.apple.product-type.framework" => Framework,
            "com.apple.product-type.tool" => CommandTool,
            "com.apple.product-type.bundle" => Bundle,
            "com.apple.product-type.bundle.unit-test"
            | "com.apple.product-type.bundle.ui-testing" => Tests,
            // The remaining Apple products are not built here.
            _ => Other,
        }
    }

    /// The external tool a legacy target builds with.
    pub fn build_tool(&self, settings: &Settings) -> Option<BuildTool> {
        let program = settings.expand(self.dict.str("buildToolPath")?, 0);
        let program = match Path::new(&program) {
            path if path.is_absolute() => path.to_path_buf(),
            path => settings.src_root().join(path),
        };
        let work = settings.expand(
            self.dict.str("buildWorkingDirectory").unwrap_or_default(),
            0,
        );
        let working_directory = if work.is_empty() {
            settings.src_root().to_path_buf()
        } else {
            let work = Path::new(&work);
            match work.is_absolute() {
                true => work.to_path_buf(),
                false => settings.src_root().join(work),
            }
        };
        Some(BuildTool {
            program: normalize(&program),
            arguments: settings
                .expand(self.dict.str("buildArgumentsString").unwrap_or_default(), 0)
                .split_whitespace()
                .map(str::to_owned)
                .collect(),
            working_directory: normalize(&working_directory),
            // The tool gets the settings table, as `xcodebuild` passes it;
            // only an explicit no keeps it out.
            pass_settings_in_environment: self.dict.int("passBuildSettingsInEnvironment")
                != Some(0),
        })
    }

    /// The merged build settings for one configuration, with `$(VAR)`
    /// expansion against the merged table. `sdk_root` is the SDK directory
    /// `$(SDKROOT)` expands to and `SDKROOT` file references resolve against.
    pub fn settings(
        &self,
        configuration: Option<&str>,
        sdk_root: Option<&Path>,
    ) -> Result<Settings> {
        self.settings_with(configuration, sdk_root, None, None)
    }

    /// The merged settings, with `built_products` answering
    /// `$(BUILT_PRODUCTS_DIR)`/`$(CONFIGURATION_BUILD_DIR)`, so that a
    /// reference to the product of another target resolves.
    pub fn settings_with(
        &self,
        configuration: Option<&str>,
        sdk_root: Option<&Path>,
        built_products: Option<&Path>,
        developer_dir: Option<&Path>,
    ) -> Result<Settings> {
        let objects = &self.project.objects;
        let project_list =
            configuration_list(objects, self.project.root.str("buildConfigurationList"));
        let target_list = configuration_list(objects, self.dict.str("buildConfigurationList"));

        let name = configuration
            .map(str::to_owned)
            .or_else(|| self.default_configuration())
            .or_else(|| self.project.default_configuration());
        let name = name.as_deref();

        let project_default =
            default_configuration_name(objects, self.project.root.str("buildConfigurationList"));
        let target_default =
            default_configuration_name(objects, self.dict.str("buildConfigurationList"));
        let project_config = pick_configuration(&project_list, name, project_default.as_deref());
        let target_config = pick_configuration(&target_list, name, target_default.as_deref());
        let project_settings = settings_of(project_config);
        let target_settings = settings_of(target_config);

        // Each configuration can draw its settings from an xcconfig file.
        // A conditional assignment in the file names an SDK; the build reads
        // the one its SDK directory carries, defaulting to the device.
        let sdk_name = sdk_root
            .map(|sdk| {
                let stem = sdk.file_name().unwrap_or_default().to_string_lossy();
                let letters: String = stem.chars().take_while(char::is_ascii_alphabetic).collect();
                letters.to_lowercase()
            })
            .unwrap_or_else(|| "iphoneos".to_owned());
        let file = |config: Option<&Dictionary>| -> Result<Dictionary> {
            let mut map = Dictionary::new();
            if let Some(path) = base_configuration(config, self.project) {
                let mut visited = Vec::new();
                parse_xcconfig(&path, &mut map, &mut visited, &sdk_name)?;
            }
            Ok(map)
        };
        let project_xcconfig = file(project_config)?;
        let target_xcconfig = file(target_config)?;
        // A project file's own conditional assignments -
        // `EXCLUDED_SOURCE_FILE_NAMES[arch=*]` - read the way an xcconfig's
        // do.
        let project_settings = resolve_conditional_keys(&project_settings, &sdk_name);
        let target_settings = resolve_conditional_keys(&target_settings, &sdk_name);

        // The layers a build reads from, lowest first: the project's file,
        // the project's settings, the target's file, the target's settings.
        // A target's base configuration sits above the project's own
        // settings, which is how CocoaPods works untouched: the app's
        // project-level `OTHER_LDFLAGS = "-ObjC"` shadows nothing, and the
        // Pods xcconfig above it adds every pod's `-fmodule-map-file` to the
        // app target's compiles and every pod's `-l` to its link. A project
        // that keeps shared settings in the project's own xcconfig — where
        // `MESON_BUILD_DIR` and friends live — is invisible without the
        // first layer.
        let map = merge_layers([
            &project_xcconfig,
            &project_settings,
            &target_xcconfig,
            &target_settings,
        ]);

        let configuration = target_config
            .and_then(|c| c.str("name"))
            .or(name)
            .unwrap_or("Debug")
            .to_owned();
        let vars = builtin_vars(self, &map, &configuration, sdk_root, built_products);
        let mut settings = Settings {
            map,
            vars,
            src_root: self.project.src_root.clone(),
            sdk_root: sdk_root.map(PathBuf::from),
            built_products: built_products.map(PathBuf::from),
            developer_dir: developer_dir.map(PathBuf::from),
            configuration,
        };
        // A target that names its own build directory — CocoaPods writes
        // `CONFIGURATION_BUILD_DIR = ${PODS_CONFIGURATION_BUILD_DIR}/<Pod>`
        // for each pod — builds its product there. The search paths of every
        // target reading the product name the same setting, so producer and
        // consumer meet in the one directory.
        let own = settings
            .map
            .str("CONFIGURATION_BUILD_DIR")
            .filter(|text| !text.trim().is_empty())
            .map(|text| settings.expand(text, 0))
            .filter(|text| !text.is_empty())
            .map(|text| {
                let path = Path::new(&text);
                if path.is_absolute() {
                    path.to_path_buf()
                } else {
                    normalize(&settings.src_root.join(path))
                }
            });
        settings.built_products = own.or(settings.built_products);
        Ok(settings)
    }

    /// The rules the target declares, in declaration order.
    pub fn rules(&self) -> Vec<Rule<'a>> {
        self.dict
            .array("buildRules")
            .unwrap_or_default()
            .iter()
            .filter_map(|id| id.as_string())
            .filter_map(|id| self.project.object(id))
            .map(|dict| Rule { dict })
            .collect()
    }

    /// The rule that builds a file of this kind. Xcode matches a source to a
    /// rule by the file's type, and a file no rule claims is compiled.
    pub fn rule_for(&self, kind: FileType) -> Option<Rule<'a>> {
        let name = kind.pbx_name();
        self.rules()
            .into_iter()
            .find(|rule| rule.file_type() == name)
    }

    /// The source files of the sources phase, resolved and classified.
    pub fn sources(&self, settings: &Settings) -> Vec<Source> {
        let locator = self.project.locator(
            settings.sdk_root(),
            settings.built_products(),
            settings.developer_dir(),
        );
        let mut sources: Vec<Source> = self
            .files(PhaseKind::Sources, &locator)
            .into_iter()
            .filter(|(file, _)| file.file_type().is_compilable())
            .filter_map(|(file, build_file)| {
                // A sources phase may name a variant group: one definition in
                // many locales. It is compiled once, from its Base localization.
                let path = if file.is_variant_group() {
                    file.localizations(&locator).into_iter().next()?.1
                } else {
                    file.resolve(&locator)?
                };
                Some(Source {
                    path,
                    kind: file.file_type(),
                    compiler_flags: build_file
                        .dict
                        .dict("settings")
                        .and_then(|settings| settings.str("COMPILER_FLAGS"))
                        .map(setting_words)
                        .unwrap_or_default(),
                })
            })
            .collect();
        // Xcode 16's synchronized folders carry the bulk of a target's
        // membership, and the sources phase lists only what the developer
        // pulled out of the folder. The two lists meet without a collision.
        for source in self.synchronized_files(settings) {
            if !source.kind.is_compilable() {
                continue;
            }
            if !sources.iter().any(|listed| listed.path == source.path) {
                sources.push(source);
            }
        }
        sources.retain(|file| !settings.excludes_source(&file.path));
        sources
    }

    /// The files Xcode 16's synchronized folders bring to this target.
    ///
    /// A folder the target lists in `fileSystemSynchronizedGroups` joins the
    /// build as a whole: every compilable file under its path compiles, and
    /// the paths its exception set for this target names stay out. A folder
    /// the target does not list adds nothing on its own — only the files its
    /// exception set for this target names, which Xcode puts into the
    /// target's membership exactly as the developer checked them. One app's
    /// notification extension compiles one class out of the app's folder
    /// this way: in its own module, so its sources name the class with no
    /// import to write.
    fn synchronized_files(&self, settings: &Settings) -> Vec<Source> {
        let listed = strings(self.dict, "fileSystemSynchronizedGroups");
        let locator = self.project.locator(
            settings.sdk_root(),
            settings.built_products(),
            settings.developer_dir(),
        );
        let mut out = Vec::new();
        for (id, value) in self.project.objects.iter() {
            let Some(group) = value.as_dictionary() else {
                continue;
            };
            if group.str("isa") != Some("PBXFileSystemSynchronizedRootGroup") {
                continue;
            }
            let file = FileReference {
                id: id.clone(),
                dict: group,
                project: self.project,
            };
            let Some(root) = file.resolve(&locator) else {
                continue;
            };
            // The exception sets naming this target: what stays out of a
            // synced folder, and the whole membership a folder outside the
            // target's list brings.
            let mut named = Vec::new();
            for ex_id in strings(group, "exceptions") {
                let Some(exceptions) = self.project.object(&ex_id) else {
                    continue;
                };
                if exceptions.str("target") != Some(self.id()) {
                    continue;
                }
                named.extend(
                    strings(exceptions, "membershipExceptions")
                        .into_iter()
                        .map(|file| normalize(&root.join(file))),
                );
            }
            let explicit_folders: Vec<_> = strings(group, "explicitFolders")
                .into_iter()
                .map(|path| root.join(path))
                .collect();
            let paths = if listed.iter().any(|group_id| group_id == id) {
                synchronized_paths(&root, &named, &explicit_folders)
            } else {
                named
                    .into_iter()
                    .flat_map(|path| {
                        if path.is_dir()
                            && !is_resource_package(&path)
                            && !explicit_folders.contains(&path)
                        {
                            synchronized_paths(&path, &[], &explicit_folders)
                        } else {
                            vec![path]
                        }
                    })
                    .collect()
            };
            out.extend(paths.into_iter().map(|path| {
                let relative = path.strip_prefix(&root).unwrap_or(&path).to_string_lossy();
                let declared = group
                    .dict("explicitFileTypes")
                    .and_then(|types| types.str(&relative));
                let kind = if explicit_folders.contains(&path) {
                    FileType::Bundle
                } else {
                    FileType::from_pbx(declared, &path.to_string_lossy())
                };
                Source {
                    path,
                    kind,
                    compiler_flags: Vec::new(),
                }
            }));
        }
        out
    }

    /// What the frameworks phase links: system frameworks and code on disk.
    pub fn links(&self, settings: &Settings) -> Vec<Link> {
        let locator = self.project.locator(
            settings.sdk_root(),
            settings.built_products(),
            settings.developer_dir(),
        );
        let mut links: Vec<Link> = self
            .files(PhaseKind::Frameworks, &locator)
            .into_iter()
            .filter_map(|(file, build_file)| {
                let name = file.file_name();
                match file.file_type() {
                    FileType::Framework => {
                        // A framework reference inside the SDK is linked by name.
                        let stem = Path::new(&name)
                            .file_stem()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .into_owned();
                        let weak = build_file
                            .dict
                            .dict("settings")
                            .and_then(|s| s.array("ATTRIBUTES"))
                            .is_some_and(|a| a.iter().any(|v| v.as_string() == Some("Weak")));
                        Some(Link::Framework { name: stem, weak })
                    }
                    FileType::StaticLibrary => file.resolve(&locator).map(Link::StaticLibrary),
                    FileType::Dylib => file.resolve(&locator).map(Link::Dylib),
                    FileType::XcFramework => file.resolve(&locator).map(Link::XcFramework),
                    _ => None,
                }
            })
            .collect();
        // Xcode 16's synchronized folders link the code they hold, as the
        // frameworks phase would: MeloNX keeps its frameworks, xcframeworks
        // and dylibs in one, and lists none of them in a phase. A framework
        // on disk links by its binary's path.
        for file in self.synchronized_files(settings) {
            let link = match file.kind {
                FileType::Framework => {
                    let stem = file.path.file_stem().unwrap_or_default().to_owned();
                    Some(Link::Dylib(file.path.join(stem)))
                }
                FileType::XcFramework => Some(Link::XcFramework(file.path.clone())),
                FileType::Dylib => Some(Link::Dylib(file.path.clone())),
                FileType::StaticLibrary => Some(Link::StaticLibrary(file.path.clone())),
                _ => None,
            };
            if let Some(link) = link.filter(|link| !links.contains(link)) {
                links.push(link);
            }
        }
        // A frameworks entry that carries a `productRef` and no file reference
        // links a product of a Swift package, which comes from the package's
        // build, not from a file the project points at.
        if let Some(phase) = self.phase(PhaseKind::Frameworks) {
            for build_file in phase.files() {
                if build_file.file_ref().is_some() {
                    continue;
                }
                if let Some(product) = build_file.product_ref() {
                    links.push(Link::Package {
                        name: product.product_name().to_owned(),
                    });
                }
            }
        }
        links
    }

    /// The header files the Headers phase publishes publicly, resolved. A
    /// framework installs these into its bundle's `Headers`, where a
    /// dependent's `#include <Name/Name.h>` reads them.
    pub fn public_headers(&self, settings: &Settings) -> Vec<PathBuf> {
        self.headers(settings, "Public", "publicHeaders")
    }

    /// The headers of the Headers phase with the visibility `attribute`, then
    /// those Xcode 16's synchronized folders give it: a folder's exception
    /// set for this target names them under `key`, relative to the folder.
    /// Signal's SignalServiceKit publishes its umbrella `SignalServiceKit.h`
    /// that way, with no Headers phase at all.
    fn headers(&self, settings: &Settings, attribute: &str, key: &str) -> Vec<PathBuf> {
        let locator = self.project.locator(
            settings.sdk_root(),
            settings.built_products(),
            settings.developer_dir(),
        );
        let mut headers: Vec<PathBuf> = self
            .files(PhaseKind::Headers, &locator)
            .into_iter()
            .filter(|(_, build)| {
                build
                    .dict
                    .dict("settings")
                    .and_then(|s| s.array("ATTRIBUTES"))
                    .is_some_and(|a| a.iter().any(|v| v.as_string() == Some(attribute)))
            })
            .filter_map(|(file, _)| file.resolve(&locator))
            .collect();
        for (id, value) in self.project.objects.iter() {
            let Some(group) = value.as_dictionary() else {
                continue;
            };
            if group.str("isa") != Some("PBXFileSystemSynchronizedRootGroup") {
                continue;
            }
            let file = FileReference {
                id: id.clone(),
                dict: group,
                project: self.project,
            };
            let Some(root) = file.resolve(&locator) else {
                continue;
            };
            for ex_id in strings(group, "exceptions") {
                let Some(exceptions) = self.project.object(&ex_id) else {
                    continue;
                };
                if exceptions.str("target") != Some(self.id()) {
                    continue;
                }
                for header in strings(exceptions, key) {
                    let path = crate::paths::on_disk(&normalize(&root.join(header)));
                    if !headers.contains(&path) {
                        headers.push(path);
                    }
                }
            }
        }
        headers.retain(|path| !settings.excludes_source(path));
        headers
    }

    /// The private headers of the headers build phase. Xcode copies these
    /// into a framework's `PrivateHeaders`, and clang searches that directory
    /// for the headers a framework module map names: MediaRTC's map
    /// declares its RTCCore module on `rtccore.h`, a private header.
    pub fn private_headers(&self, settings: &Settings) -> Vec<PathBuf> {
        self.headers(settings, "Private", "privateHeaders")
    }

    /// The resource files of the resources phase.
    pub fn resources(&self, settings: &Settings) -> Vec<Resource> {
        let locator = self.project.locator(
            settings.sdk_root(),
            settings.built_products(),
            settings.developer_dir(),
        );
        let mut resources: Vec<Resource> = self
            .files(PhaseKind::Resources, &locator)
            .into_iter()
            .flat_map(|(file, _)| {
                // A variant group expands to one resource per locale; Xcode
                // copies each into the bundle's `<locale>.lproj` directory.
                let localizations = file.localizations(&locator);
                if localizations.is_empty() {
                    return file
                        .resolve(&locator)
                        .into_iter()
                        .map(|path| Resource {
                            path,
                            kind: file.file_type(),
                            locale: None,
                        })
                        .collect::<Vec<_>>();
                }
                localizations
                    .into_iter()
                    .map(|(locale, path)| Resource {
                        path,
                        kind: file.file_type(),
                        locale: Some(locale),
                    })
                    .collect::<Vec<_>>()
            })
            .collect();
        for file in self.synchronized_files(settings) {
            if !is_synchronized_resource(&file.path, file.kind)
                || settings.info_plist().as_ref() == Some(&file.path)
                || settings.entitlements().as_ref() == Some(&file.path)
                || resources.iter().any(|resource| resource.path == file.path)
            {
                continue;
            }
            let locale = file.path.ancestors().skip(1).find_map(|parent| {
                (parent.extension()?.to_str()? == "lproj")
                    .then(|| parent.file_stem()?.to_str().map(str::to_owned))
                    .flatten()
            });
            resources.push(Resource {
                path: file.path,
                kind: file.kind,
                locale,
            });
        }
        resources.retain(|file| !settings.excludes_source(&file.path));
        resources
    }

    /// The files of every CopyFiles phase, resolved, each with the directory
    /// inside the bundle it lands in and whether its copy leaves out the
    /// headers and modules a framework builds against (`RemoveHeadersOnCopy`).
    pub fn copied_files(&self, settings: &Settings) -> Vec<(PathBuf, String, bool)> {
        let locator = self.project.locator(
            settings.sdk_root(),
            settings.built_products(),
            settings.developer_dir(),
        );
        let mut out = Vec::new();
        for phase in self.phases() {
            let Phase::CopyFiles {
                files,
                dst_path,
                dst_subfolder_spec,
            } = phase
            else {
                continue;
            };
            // `dstPath` names its folder through settings: an app copies its
            // foundation extensions to `$(EXTENSIONS_FOLDER_PATH)`, which only
            // resolves after expansion.
            let dir = copy_destination(&settings.expand(&dst_path, 0), dst_subfolder_spec);
            for file in files {
                if let Some(path) = file.file_ref().and_then(|f| f.resolve(&locator)) {
                    let headerless = file
                        .dict
                        .dict("settings")
                        .and_then(|s| s.array("ATTRIBUTES"))
                        .is_some_and(|a| {
                            a.iter()
                                .any(|v| v.as_string() == Some("RemoveHeadersOnCopy"))
                        });
                    out.push((path, dir.clone(), headerless));
                }
            }
        }
        // A synchronized folder puts files into one of this target's copy
        // phases through an exception set naming the phase: MeloNX embeds its
        // frameworks, xcframeworks and dylibs this way, each with the
        // attributes the set gives it.
        let phase_ids = strings(self.dict, "buildPhases");
        for (id, value) in self.project.objects.iter() {
            let Some(group) = value.as_dictionary() else {
                continue;
            };
            if group.str("isa") != Some("PBXFileSystemSynchronizedRootGroup") {
                continue;
            }
            let folder = FileReference {
                id: id.clone(),
                dict: group,
                project: self.project,
            };
            let Some(root) = folder.resolve(&locator) else {
                continue;
            };
            for ex_id in strings(group, "exceptions") {
                let Some(exceptions) = self.project.object(&ex_id) else {
                    continue;
                };
                if exceptions.str("isa")
                    != Some("PBXFileSystemSynchronizedGroupBuildPhaseMembershipExceptionSet")
                {
                    continue;
                }
                let Some(phase_id) = exceptions.str("buildPhase") else {
                    continue;
                };
                if !phase_ids.iter().any(|id| id == phase_id) {
                    continue;
                }
                let Some(Phase::CopyFiles {
                    dst_path,
                    dst_subfolder_spec,
                    ..
                }) = self
                    .project
                    .object(phase_id)
                    .map(|phase| Phase::new(phase, self.project))
                else {
                    continue;
                };
                let dir = copy_destination(&settings.expand(&dst_path, 0), dst_subfolder_spec);
                let attributes = exceptions.dict("attributesByRelativePath");
                for relative in strings(exceptions, "membershipExceptions") {
                    let headerless = attributes
                        .and_then(|a| a.array(&relative))
                        .is_some_and(|a| {
                            a.iter()
                                .any(|v| v.as_string() == Some("RemoveHeadersOnCopy"))
                        });
                    let path = normalize(&root.join(&relative));
                    if !out.iter().any(|(p, _, _)| *p == path) {
                        out.push((path, dir.clone(), headerless));
                    }
                }
            }
        }
        out
    }

    /// The shell script phases, in build order.
    pub fn scripts(&self) -> Vec<Script> {
        self.phases()
            .into_iter()
            .filter_map(|phase| match phase {
                Phase::ShellScript {
                    name,
                    script,
                    input_files,
                    output_files,
                    always_out_of_date,
                } => Some(Script {
                    name,
                    script,
                    input_files,
                    output_files,
                    always_out_of_date,
                }),
                _ => None,
            })
            .collect()
    }

    /// The build files of one phase, each paired with its file reference.
    fn files(&self, kind: PhaseKind, locator: &Locator) -> Vec<(FileReference<'a>, BuildFile<'a>)> {
        let Some(phase) = self.phase(kind) else {
            return Vec::new();
        };
        phase
            .files()
            .into_iter()
            .filter_map(|build_file| {
                let file = build_file.file_ref()?;
                // An unresolvable reference (a product directory that is not
                // being built) is skipped rather than guessed at.
                file.resolve(locator)?;
                Some((file, build_file))
            })
            .collect()
    }
}

/// What a build has to do for a target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetKind {
    /// `.app`: compile, link, assemble the bundle.
    App,
    /// `.appex`: the same, inside the host app's `PlugIns`.
    AppExtension,
    /// `.framework`: compile, link as a dynamic library, assemble the bundle.
    Framework,
    /// `.a`: compile, then archive.
    StaticLibrary,
    /// `.bundle`: a folder of resources - CocoaPods gives each pod's privacy
    /// manifest one - assembled like any bundle, with no binary.
    Bundle,
    CommandTool,
    Tests,
    /// `PBXLegacyTarget`: build by running an external tool.
    Legacy,
    /// `PBXAggregateTarget`: build by running its script phases.
    Aggregate,
    /// A product kind xtool does not build.
    Other,
}

/// The external tool a `PBXLegacyTarget` builds with, as the project spells it.
pub struct BuildTool {
    pub program: PathBuf,
    pub arguments: Vec<String>,
    pub working_directory: PathBuf,
    /// `passBuildSettingsInEnvironment`: the settings table is the environment.
    pub pass_settings_in_environment: bool,
}

/// Where the target's configuration gets its xcconfig from.
fn base_configuration(config: Option<&Dictionary>, project: &Project) -> Option<PathBuf> {
    let id = config?.str("baseConfigurationReference")?;
    let dict = project.object(id)?;
    let raw = dict.str("path").or_else(|| dict.str("name"))?;
    let path = Path::new(raw);
    if path.is_absolute() {
        return Some(path.to_path_buf());
    }
    let path = match dict.str("sourceTree").unwrap_or("<group>") {
        "SOURCE_ROOT" => normalize(&project.src_root.join(path)),
        _ => normalize(&project.group_base(id).join(path)),
    };
    Some(crate::paths::on_disk(&path))
}

/// Merge setting layers, lowest first. A layer inherits from the layers below
/// in two spellings: `$(inherited)`, and the setting's own name. One app
/// config reads `PRODUCT_BUNDLE_IDENTIFIER = $(PRODUCT_BUNDLE_IDENTIFIER)` and
/// its file provider `"$(PRODUCT_BUNDLE_IDENTIFIER).FileProvider"`; both ask
/// for what the layers below merged to - `com.example.Shell`, suffixed where a suffix
/// is written - and no layer of its own answers a reference to itself.
fn merge_layers<'a>(layers: impl IntoIterator<Item = &'a Dictionary>) -> Dictionary {
    let mut out = Dictionary::new();
    for layer in layers {
        for (key, value) in layer {
            let reference = format!("$({key})");
            let merged = if has_inherited(value) || has_reference(value, &reference) {
                let inherited = out.get(key).map(words).unwrap_or_default();
                let mut merged = Vec::new();
                for word in words(value) {
                    if word == "$(inherited)" {
                        merged.extend(inherited.iter().cloned());
                    } else if word.contains(&reference) {
                        // Replacing inside the word is what keeps the suffix
                        // the project wrote beside the reference.
                        let spliced: Vec<String> =
                            inherited.iter().map(|w| escape_word(w)).collect();
                        merged.extend(setting_words(
                            &escape_word(&word).replace(&reference, &spliced.join(" ")),
                        ));
                    } else {
                        merged.push(word);
                    }
                }
                // The merged words are split again when read, so each is
                // stored spelled to read back as itself.
                Value::from(
                    merged
                        .iter()
                        .map(|word| Value::from(escape_word(word)))
                        .collect::<Vec<Value>>(),
                )
            } else {
                value.clone()
            };
            out.insert(key.clone(), merged);
        }
    }
    out
}

fn has_reference(value: &Value, reference: &str) -> bool {
    match value {
        Value::String(s) => s.contains(reference),
        Value::Array(items) => items.iter().any(|item| has_reference(item, reference)),
        _ => false,
    }
}

fn has_inherited(value: &Value) -> bool {
    match value {
        Value::String(s) => s.contains("$(inherited)"),
        Value::Array(items) => items.iter().any(has_inherited),
        _ => false,
    }
}

/// A setting value as words: array items in order, a string split as
/// `setting_words` splits it, numbers as one token.
fn words(value: &Value) -> Vec<String> {
    match value {
        Value::Array(items) => items.iter().flat_map(words).collect(),
        Value::String(s) => setting_words(s),
        Value::Boolean(b) => vec![if *b { "YES" } else { "NO" }.to_owned()],
        _ => value
            .as_signed_integer()
            .map(|i| vec![i.to_string()])
            .or_else(|| value.as_real().map(|r| vec![r.to_string()]))
            .unwrap_or_default(),
    }
}

/// Split on whitespace, honouring `"…"` and `'…'`: a PlistBuddy command's
/// words, whose backslashes stay for its key path's `\:`.
pub(crate) fn shell_words(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut word = String::new();
    let mut quote = None::<char>;
    let mut started = false;
    for c in text.chars() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                } else {
                    word.push(c);
                }
            }
            None if c == '"' || c == '\'' => {
                quote = Some(c);
                started = true;
            }
            None if c.is_whitespace() => {
                if started {
                    out.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            None => {
                word.push(c);
                started = true;
            }
        }
    }
    if started {
        out.push(word);
    }
    out
}

/// A string-list setting's elements as swift-build parses them: split on
/// whitespace outside `"…"` and `'…'`, a backslash taking the next character
/// as written, in quotes or out. MeloNX searches
/// `$(PROJECT_DIR)/MeloNX/Dependencies/Dynamic\ Libraries`, one directory.
pub(crate) fn setting_words(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut word = String::new();
    let mut quote = None::<char>;
    let mut started = false;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            // swift-build reports a trailing backslash; it stays as written.
            word.push(chars.next().unwrap_or('\\'));
            started = true;
            continue;
        }
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                } else {
                    word.push(c);
                }
            }
            None if c == '"' || c == '\'' => {
                quote = Some(c);
                started = true;
            }
            None if c.is_whitespace() => {
                if started {
                    out.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            None => {
                word.push(c);
                started = true;
            }
        }
    }
    if started {
        out.push(word);
    }
    out
}

/// `word` spelled for `setting_words` to read back as that one word.
fn escape_word(word: &str) -> String {
    if word.is_empty() {
        return "\"\"".to_owned();
    }
    let mut out = String::with_capacity(word.len());
    for c in word.chars() {
        if c.is_whitespace() || matches!(c, '"' | '\'' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// The variables a build always has, on top of the settings.
fn builtin_vars(
    target: &Target<'_>,
    map: &Dictionary,
    configuration: &str,
    sdk_root: Option<&Path>,
    built_products: Option<&Path>,
) -> BTreeMap<String, String> {
    let project = target.project;
    let mut vars = BTreeMap::new();
    vars.insert("PROJECT_NAME".to_owned(), project.name.clone());
    vars.insert(
        "PROJECT_DIR".to_owned(),
        path_string(project.project_parent()),
    );
    vars.insert("SRCROOT".to_owned(), path_string(&project.src_root));
    vars.insert("SOURCE_ROOT".to_owned(), path_string(&project.src_root));
    vars.insert("TARGET_NAME".to_owned(), target.name().to_owned());
    // Xcode's older spelling, which CocoaPods' resources script still reads.
    vars.insert("TARGETNAME".to_owned(), target.name().to_owned());
    // The setting that holds the deployment target of the platform built
    // for: CocoaPods' scripts read the target through it, `${!NAME}`.
    vars.insert(
        "DEPLOYMENT_TARGET_SETTING_NAME".to_owned(),
        "IPHONEOS_DEPLOYMENT_TARGET".to_owned(),
    );
    vars.insert("CONFIGURATION".to_owned(), configuration.to_owned());
    // Xcode hands the user's Library directory to the build, and CocoaPods'
    // prebuild caches - the RTCCore pod's checksum check reads one - live
    // under it.
    if let Some(home) = std::env::var_os("HOME") {
        vars.insert(
            "USER_LIBRARY_DIR".to_owned(),
            path_string(&Path::new(&home).join("Library")),
        );
    }
    // A setting named the same way wins over the built-in, except for SDKROOT:
    // the setting is the SDK *name* ("iphoneos"), while `$(SDKROOT)` in a path
    // is the SDK directory, which is what a build needs.
    if let Some(sdk) = sdk_root {
        vars.insert("SDKROOT".to_owned(), path_string(sdk));
        vars.insert(
            "SDK_DIR".to_owned(),
            path_string(sdk.parent().unwrap_or(sdk)),
        );
        // `iPhoneOS27.1.sdk` is the platform name plus the SDK version, which
        // is what `PLATFORM_NAME` and `SDK_NAME` carry.
        let stem = sdk
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .trim_end_matches(".sdk")
            .to_owned();
        let letters: String = stem.chars().take_while(char::is_ascii_alphabetic).collect();
        let platform = letters.to_lowercase();
        let version = stem[letters.len()..].to_owned();
        vars.insert("PLATFORM_NAME".to_owned(), platform.clone());
        vars.insert("SDK_NAME".to_owned(), format!("{platform}{version}"));
        vars.insert("SDK_VERSION".to_owned(), version);
    }
    // One directory holds the products of a build; Xcode spells it three
    // ways and scripts use whichever they were written against. A setting of
    // the target answers first — CocoaPods names each pod its own
    // `CONFIGURATION_BUILD_DIR`, and the pod's product belongs there.
    if let Some(products) = built_products {
        for key in [
            "BUILT_PRODUCTS_DIR",
            "CONFIGURATION_BUILD_DIR",
            "TARGET_BUILD_DIR",
        ] {
            if map.str(key).is_none() {
                vars.insert(key.to_owned(), path_string(products));
            }
        }
        // CocoaPods builds its tree from `BUILD_DIR`, the directory the
        // configuration's products directory sits in, and spells that one
        // `$(CONFIGURATION)$(EFFECTIVE_PLATFORM_NAME)`.
        vars.insert(
            "BUILD_DIR".to_owned(),
            path_string(products.parent().unwrap_or(products)),
        );
        vars.insert("EFFECTIVE_PLATFORM_NAME".to_owned(), "-iphoneos".to_owned());
    }
    for (key, value) in [
        ("PRODUCT_NAME", target.product_name()),
        ("EXECUTABLE_NAME", target.product_name()),
        ("PRODUCT_MODULE_NAME", "$(PRODUCT_NAME:c99extidentifier)"),
        ("IPHONEOS_DEPLOYMENT_TARGET", crate::pack::MIN_OS_VERSION),
        ("EXTENSIONS_FOLDER_PATH", "Extensions"),
        ("SWIFT_VERSION", "5.0"),
        ("ARCHS", "arm64"),
        // Xcode's architecture lists. A project from Xcode 4 names
        // `$(ARCHS_STANDARD_32_BIT)`, which is armv7: the iPad 1 and the
        // iPhone 4 run nothing else.
        ("ARCHS_STANDARD", "arm64"),
        ("ARCHS_STANDARD_64_BIT", "arm64"),
        ("ARCHS_STANDARD_32_BIT", "armv7"),
        ("ARCHS_STANDARD_INCLUDING_64_BIT", "arm64"),
        ("DEVELOPMENT_LANGUAGE", "en"),
    ] {
        if map.str(key).is_none() {
            vars.insert(key.to_owned(), value.to_owned());
        }
    }
    // The bundle's folder within the products directory: the wrapper's own
    // name. A CopyFiles phase names its destination through it — the watch
    // app embed writes `$(CONTENTS_FOLDER_PATH)/Watch` — and an expansion
    // that answers nothing turns that into a path at the filesystem root.
    if map.str("CONTENTS_FOLDER_PATH").is_none() {
        let wrapper = target
            .product_file_name()
            .unwrap_or_else(|| format!("{}.app", target.product_name()));
        vars.insert("CONTENTS_FOLDER_PATH".to_owned(), wrapper);
    }
    vars
}

fn path_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// The merged, expanded build settings of one target configuration.
pub struct Settings {
    map: Dictionary,
    vars: BTreeMap<String, String>,
    src_root: PathBuf,
    sdk_root: Option<PathBuf>,
    built_products: Option<PathBuf>,
    developer_dir: Option<PathBuf>,
    configuration: String,
}

/// The upcoming-feature settings Xcode shows, each with the name the
/// compiler gives the feature. Xcode hands a checked setting to swiftc as
/// `-enable-upcoming-feature`, and the setting's own key is not the
/// compiler's name: `DISABLE_OUTWARD_ACTOR_ISOLATION` names
/// `DisableOutwardActorInference`, `IMPORT_OBJC_FORWARD_DECLS` names
/// `ImportObjcForwardDeclarations`. A key Xcode has no checkbox for is
/// ignored, the way xcodebuild ignores it.
const UPCOMING_FEATURES: &[(&str, &str)] = &[
    (
        "SWIFT_UPCOMING_FEATURE_CONCISE_MAGIC_FILE",
        "ConciseMagicFile",
    ),
    (
        "SWIFT_UPCOMING_FEATURE_DEPRECATE_APPLICATION_MAIN",
        "DeprecateApplicationMain",
    ),
    (
        "SWIFT_UPCOMING_FEATURE_DISABLE_OUTWARD_ACTOR_ISOLATION",
        "DisableOutwardActorInference",
    ),
    (
        "SWIFT_UPCOMING_FEATURE_FORWARD_TRAILING_CLOSURES",
        "ForwardTrailingClosures",
    ),
    (
        "SWIFT_UPCOMING_FEATURE_IMPLICIT_OPEN_EXISTENTIALS",
        "ImplicitOpenExistentials",
    ),
    (
        "SWIFT_UPCOMING_FEATURE_IMPORT_OBJC_FORWARD_DECLS",
        "ImportObjcForwardDeclarations",
    ),
    (
        "SWIFT_UPCOMING_FEATURE_INFER_SENDABLE_FROM_CAPTURES",
        "InferSendableFromCaptures",
    ),
    (
        "SWIFT_UPCOMING_FEATURE_INTERNAL_IMPORTS_BY_DEFAULT",
        "InternalImportsByDefault",
    ),
    (
        "SWIFT_UPCOMING_FEATURE_ISOLATED_DEFAULT_VALUES",
        "IsolatedDefaultValues",
    ),
];

impl Settings {
    pub fn configuration(&self) -> &str {
        &self.configuration
    }

    pub fn src_root(&self) -> &Path {
        &self.src_root
    }

    pub fn sdk_root(&self) -> Option<&Path> {
        self.sdk_root.as_deref()
    }

    /// `BUILT_PRODUCTS_DIR`: where the products of the build are written.
    pub fn built_products(&self) -> Option<&Path> {
        self.built_products.as_deref()
    }

    /// `DEVELOPER_DIR`: the bundle's developer directory, which a file
    /// reference into an SDK's own headers resolves against.
    pub fn developer_dir(&self) -> Option<&Path> {
        self.developer_dir.as_deref()
    }

    /// Every setting, expanded, as a build environment.
    /// `passBuildSettingsInEnvironment` hands the whole table to a legacy
    /// target's tool, and the built-in variables overwrite settings of the
    /// same name the way they do in a build: `SDKROOT` in the environment is
    /// the SDK directory, not the SDK name.
    pub fn environment(&self) -> BTreeMap<String, String> {
        let mut env = BTreeMap::new();
        for (key, value) in &self.map {
            env.insert(key.clone(), self.expand(&words(value).join(" "), 0));
        }
        for (key, value) in &self.vars {
            env.insert(key.clone(), self.expand(value, 0));
        }
        env
    }

    /// The raw merged value of one setting.
    pub fn raw(&self, key: &str) -> Option<&Value> {
        self.map.get(key)
    }

    /// Every setting key, for `project info`.
    pub fn keys(&self) -> Vec<String> {
        self.map.keys().cloned().collect()
    }

    /// One setting, expanded. A built-in variable answers when the settings
    /// table has no key of its own, the way `EXECUTABLE_NAME` is derived from
    /// the product name.
    pub fn get(&self, key: &str) -> Option<String> {
        match self.map.get(key) {
            Some(v) => Some(self.expand(&words(v).join(" "), 0)),
            None => self.var(key).map(|v| self.expand(&v, 0)),
        }
    }

    /// One setting as a list, expanded word by word. An expansion that
    /// produced nothing — an empty `$(inherited)` layer — contributes no word.
    pub fn list(&self, key: &str) -> Vec<String> {
        let raw = match self.map.get(key) {
            Some(v) => words(v),
            None => match self.var(key) {
                Some(v) => setting_words(&v),
                None => return Vec::new(),
            },
        };
        raw.into_iter()
            .map(|w| self.expand(&w, 0))
            .filter(|w| !w.is_empty())
            .collect()
    }

    /// Whether Xcode leaves `path` out of the target's build phases: a
    /// pattern of `EXCLUDED_SOURCE_FILE_NAMES` matches it, and none of
    /// `INCLUDED_SOURCE_FILE_NAMES`, which is read after. Signal's app
    /// target takes `SignalTests/Assets/input_video.mp4` from a folder's
    /// exception and excludes it again here; the file is not in the tree.
    pub fn excludes_source(&self, path: &Path) -> bool {
        let matches = |key: &str| {
            self.list(key)
                .iter()
                .any(|pattern| file_name_matches(pattern, path))
        };
        matches("EXCLUDED_SOURCE_FILE_NAMES") && !matches("INCLUDED_SOURCE_FILE_NAMES")
    }

    /// `YES`/`NO` settings; `default` when the key is absent.
    pub fn flag(&self, key: &str, default: bool) -> bool {
        match self.map.str(key) {
            Some("YES") => true,
            Some("NO") => false,
            _ => default,
        }
    }

    fn var(&self, name: &str) -> Option<String> {
        // An array setting expands to its words joined, the way
        // `$(NINJA_TARGETS)` reaches a legacy target's argument line.
        self.vars
            .get(name)
            .cloned()
            .or_else(|| self.map.get(name).map(|value| words(value).join(" ")))
    }

    /// Expand `$(VAR)` references, nested included, with a depth cap:
    /// recursive settings exist, and a build system must not loop on them.
    pub fn expand(&self, text: &str, depth: u8) -> String {
        const MAX_DEPTH: u8 = 12;
        // `$(` opens a reference in Xcode's own spelling, `${` in the one
        // CocoaPods' xcconfigs write: the name inside reads the same.
        let open = |text: &str| match (text.find("$("), text.find("${")) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        let mut out = String::new();
        let mut rest = text;
        while let Some(at) = open(rest) {
            out.push_str(&rest[..at]);
            let (open_c, close_c) = match rest.as_bytes()[at + 1] {
                b'{' => ('{', '}'),
                _ => ('(', ')'),
            };
            let tail = &rest[at + 2..];
            let mut nesting = 1usize;
            let mut end = None;
            for (index, c) in tail.char_indices() {
                if c == open_c {
                    nesting += 1;
                } else if c == close_c {
                    nesting -= 1;
                    if nesting == 0 {
                        end = Some(index);
                        break;
                    }
                }
            }
            let Some(end) = end else {
                out.push_str(&rest[at..]);
                return out;
            };
            // Xcode derives module names using its identifier modifier.
            let mut parts = tail[..end].split(':');
            let name = parts.next().unwrap_or_default();
            let modifiers: Vec<_> = parts.collect();
            // A name built out of a setting names a setting of its own. One app
            // chooses its log handler with
            // `APP_LOGGER = $(APP_LOGGER_$(PLATFORM_NAME))`, and the name
            // exists only once the inner reference is read: looking the
            // unexpanded name up finds nothing, and the setting is empty.
            let name = if name.contains('$') {
                self.expand(name, depth + 1)
            } else {
                name.to_owned()
            };
            if depth < MAX_DEPTH && name != "inherited" {
                if let Some(value) = self.var(&name) {
                    let mut value = self.expand(&value, depth + 1);
                    for modifier in &modifiers {
                        if matches!(*modifier, "c99extidentifier" | "identifier") {
                            value = crate::xcodebuild::module_name(&value);
                        }
                    }
                    out.push_str(&value);
                }
            }
            rest = &tail[end + 1..];
        }
        out.push_str(rest);
        out
    }

    /// A path setting resolved against `SRCROOT`, as Xcode treats the relative
    /// values of file-path settings.
    pub fn path_setting(&self, key: &str) -> Option<PathBuf> {
        let text = self.get(key)?;
        if text.is_empty() {
            return None;
        }
        let path = Path::new(&text);
        Some(if path.is_absolute() {
            path.to_path_buf()
        } else {
            normalize(&self.src_root.join(path))
        })
    }

    pub fn product_name(&self) -> String {
        self.get("PRODUCT_NAME").unwrap_or_default()
    }

    pub fn executable_name(&self) -> String {
        self.get("EXECUTABLE_NAME").unwrap_or_default()
    }

    pub fn bundle_id(&self) -> Option<String> {
        let id = self.get("PRODUCT_BUNDLE_IDENTIFIER")?;
        (!id.is_empty()).then_some(id)
    }

    pub fn deployment_target(&self) -> String {
        self.get("IPHONEOS_DEPLOYMENT_TARGET")
            .unwrap_or_else(|| crate::pack::MIN_OS_VERSION.to_owned())
    }

    /// The SDKROOT *setting*: a name like `iphoneos`, `iphoneos18.2` or
    /// `macosx`. The built-in variable of the same name is the SDK directory,
    /// so this reads the settings table alone; a target declaring no SDKROOT
    /// builds for the device, the way Xcode's own default does.
    pub fn sdk_setting(&self) -> String {
        self.map
            .str("SDKROOT")
            .map(|value| self.expand(value, 0))
            .unwrap_or_else(|| "iphoneos".to_owned())
    }

    pub fn archs(&self) -> Vec<String> {
        let archs = self.list("ARCHS");
        if archs.is_empty() {
            vec!["arm64".to_owned()]
        } else {
            archs
        }
    }

    pub fn swift_version(&self) -> String {
        self.get("SWIFT_VERSION")
            .unwrap_or_else(|| "5.0".to_owned())
    }

    /// The features a checked `SWIFT_UPCOMING_FEATURE_*` setting names, under
    /// the name the compiler gives them. One app turns all of them on at the
    /// project level while migrating to Swift 6, and the module-wide import
    /// rule of `InternalImportsByDefault` decides whether a module that
    /// writes both `private import M` and a plain `import M` compiles.
    pub fn upcoming_features(&self) -> Vec<&'static str> {
        UPCOMING_FEATURES
            .iter()
            .filter(|(key, _)| self.flag(key, false))
            .map(|(_, feature)| *feature)
            .collect()
    }

    /// The `INFOPLIST_FILE` the bundle's Info.plist comes from.
    pub fn info_plist(&self) -> Option<PathBuf> {
        self.path_setting("INFOPLIST_FILE")
    }

    pub fn entitlements(&self) -> Option<PathBuf> {
        self.path_setting("CODE_SIGN_ENTITLEMENTS")
    }

    pub fn bridging_header(&self) -> Option<PathBuf> {
        self.path_setting("SWIFT_OBJC_BRIDGING_HEADER")
    }

    /// The `GCC_PREFIX_HEADER` every compile of the target includes first,
    /// whose macros answer the headers it reads - CocoaPods writes one per
    /// pod, importing the platform's SDK so `TARGET_OS_*` is decided.
    pub fn prefix_header(&self) -> Option<PathBuf> {
        self.path_setting("GCC_PREFIX_HEADER")
    }

    pub fn header_search_paths(&self) -> Vec<String> {
        self.list("HEADER_SEARCH_PATHS")
    }

    pub fn library_search_paths(&self) -> Vec<String> {
        self.list("LIBRARY_SEARCH_PATHS")
    }

    /// `SWIFT_INCLUDE_PATHS`: the directories a Swift compile searches for
    /// modules, which CocoaPods spells for the pods a target imports.
    pub fn swift_include_paths(&self) -> Vec<String> {
        self.list("SWIFT_INCLUDE_PATHS")
    }

    pub fn framework_search_paths(&self) -> Vec<String> {
        self.list("FRAMEWORK_SEARCH_PATHS")
    }

    pub fn runpath_search_paths(&self) -> Vec<String> {
        self.list("LD_RUNPATH_SEARCH_PATHS")
    }

    pub fn other_c_flags(&self) -> Vec<String> {
        self.list("OTHER_CFLAGS")
    }

    pub fn other_swift_flags(&self) -> Vec<String> {
        self.list("OTHER_SWIFT_FLAGS")
    }

    pub fn other_ld_flags(&self) -> Vec<String> {
        self.list("OTHER_LDFLAGS")
    }

    pub fn swift_conditions(&self) -> Vec<String> {
        self.list("SWIFT_ACTIVE_COMPILATION_CONDITIONS")
    }

    pub fn c_defines(&self) -> Vec<String> {
        self.list("GCC_PREPROCESSOR_DEFINITIONS")
    }

    pub fn marketing_version(&self) -> Option<String> {
        self.get("MARKETING_VERSION")
    }

    pub fn current_project_version(&self) -> Option<String> {
        self.get("CURRENT_PROJECT_VERSION")
    }

    pub fn targeted_device_family(&self) -> Vec<String> {
        self.list("TARGETED_DEVICE_FAMILY")
    }

    pub fn code_signing_allowed(&self) -> bool {
        self.flag("CODE_SIGNING_ALLOWED", true)
    }

    /// The asset catalog icon name, when the target declares one.
    pub fn app_icon_name(&self) -> Option<String> {
        let name = self.get("ASSETCATALOG_COMPILER_APPICON_NAME")?;
        (!name.is_empty()).then_some(name)
    }

    pub fn c_language_standard(&self) -> Option<String> {
        self.get("GCC_C_LANGUAGE_STANDARD")
    }

    pub fn swift_optimization(&self) -> Option<String> {
        self.get("SWIFT_OPTIMIZATION_LEVEL")
    }

    pub fn gcc_optimization(&self) -> Option<String> {
        self.get("GCC_OPTIMIZATION_LEVEL")
    }

    pub fn debug_info_format(&self) -> Option<String> {
        self.get("DEBUG_INFORMATION_FORMAT")
    }

    pub fn objc_arc(&self) -> bool {
        self.flag("CLANG_ENABLE_OBJC_ARC", true)
    }
}

/// One build phase of a target.
#[derive(Clone)]
pub enum Phase<'a> {
    Sources {
        files: Vec<BuildFile<'a>>,
    },
    Headers {
        files: Vec<BuildFile<'a>>,
    },
    Frameworks {
        files: Vec<BuildFile<'a>>,
    },
    Resources {
        files: Vec<BuildFile<'a>>,
    },
    CopyFiles {
        files: Vec<BuildFile<'a>>,
        dst_path: String,
        /// `dstSubfolderSpec`: the standard folder `dstPath` hangs off.
        dst_subfolder_spec: i64,
    },
    ShellScript {
        name: String,
        script: String,
        input_files: Vec<String>,
        output_files: Vec<String>,
        always_out_of_date: bool,
    },
    /// A phase kind xtool does not run; its files are not read.
    Other {
        isa: String,
    },
}

/// The phase kinds a build cares about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PhaseKind {
    Sources,
    Headers,
    Frameworks,
    Resources,
    CopyFiles,
    ShellScript,
}

impl<'a> Phase<'a> {
    fn new(dict: &'a Dictionary, project: &'a Project) -> Phase<'a> {
        let isa = dict.str("isa").unwrap_or_default();
        let files = || {
            dict.array("files")
                .unwrap_or_default()
                .iter()
                .filter_map(|id| id.as_string())
                .filter_map(|id| project.object(id).map(|file| (id.to_owned(), file)))
                .map(|(id, file)| BuildFile {
                    id,
                    dict: file,
                    project,
                })
                .collect()
        };
        match isa {
            "PBXSourcesBuildPhase" => Phase::Sources { files: files() },
            "PBXHeadersBuildPhase" => Phase::Headers { files: files() },
            "PBXFrameworksBuildPhase" => Phase::Frameworks { files: files() },
            "PBXResourcesBuildPhase" => Phase::Resources { files: files() },
            "PBXCopyFilesBuildPhase" => Phase::CopyFiles {
                files: files(),
                dst_path: dict.str("dstPath").unwrap_or_default().to_owned(),
                dst_subfolder_spec: dict.int("dstSubfolderSpec").unwrap_or(0),
            },
            "PBXShellScriptBuildPhase" => Phase::ShellScript {
                name: dict.str("name").unwrap_or_default().to_owned(),
                script: dict.str("shellScript").unwrap_or_default().to_owned(),
                // Xcode spells a script phase's files `inputPaths` and
                // `outputPaths`; the `inputFiles` spelling belongs to a
                // build rule. CocoaPods' phases name the paths, and its
                // scripts read them back as SCRIPT_INPUT_FILE_N.
                input_files: string_list(
                    dict.array("inputPaths")
                        .or_else(|| dict.array("inputFiles")),
                ),
                output_files: string_list(
                    dict.array("outputPaths")
                        .or_else(|| dict.array("outputFiles")),
                ),
                always_out_of_date: dict.int("alwaysOutOfDate").unwrap_or(0) == 1,
            },
            other => Phase::Other {
                isa: other.to_owned(),
            },
        }
    }

    pub fn kind(&self) -> Option<PhaseKind> {
        Some(match self {
            Phase::Sources { .. } => PhaseKind::Sources,
            Phase::Headers { .. } => PhaseKind::Headers,
            Phase::Frameworks { .. } => PhaseKind::Frameworks,
            Phase::Resources { .. } => PhaseKind::Resources,
            Phase::CopyFiles { .. } => PhaseKind::CopyFiles,
            Phase::ShellScript { .. } => PhaseKind::ShellScript,
            Phase::Other { .. } => return None,
        })
    }

    pub fn files(&self) -> Vec<BuildFile<'a>> {
        match self {
            Phase::Sources { files }
            | Phase::Headers { files }
            | Phase::Frameworks { files }
            | Phase::Resources { files }
            | Phase::CopyFiles { files, .. } => files.clone(),
            _ => Vec::new(),
        }
    }
}

fn string_list(items: Option<&[Value]>) -> Vec<String> {
    items
        .unwrap_or_default()
        .iter()
        .filter_map(|v| v.as_string())
        .map(str::to_owned)
        .collect()
}

/// A `PBXBuildFile`: one file in one phase, with its per-phase settings.
#[derive(Clone)]
pub struct BuildFile<'a> {
    id: String,
    dict: &'a Dictionary,
    project: &'a Project,
}

impl<'a> BuildFile<'a> {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn file_ref(&self) -> Option<FileReference<'a>> {
        let id = self.dict.str("fileRef")?;
        let dict = self.project.object(id)?;
        Some(FileReference {
            id: id.to_owned(),
            dict,
            project: self.project,
        })
    }

    /// The package product a frameworks entry links.
    pub fn product_ref(&self) -> Option<ProductDependency<'a>> {
        self.project
            .product_dependency(self.dict.str("productRef")?)
    }
}

/// A Swift package the project depends on: `XCRemoteSwiftPackageReference`
/// (a git URL) or `XCLocalSwiftPackageReference` (a directory on disk).
#[derive(Clone)]
pub struct PackageReference<'a> {
    id: String,
    dict: &'a Dictionary,
}

impl<'a> PackageReference<'a> {
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The `repositoryURL` of a remote reference.
    pub fn repository_url(&self) -> Option<&str> {
        self.dict.str("repositoryURL")
    }

    /// The directory of a local reference, relative to the project.
    pub fn relative_path(&self) -> Option<&str> {
        self.dict.str("relativePath")
    }

    /// What the reference requires of its package.
    pub fn requirement(&self) -> Requirement {
        Requirement::of(self.dict)
    }

    /// The package's SwiftPM identity. A local reference has none.
    pub fn identity(&self) -> Option<String> {
        self.repository_url().map(package_identity)
    }
}

/// The SwiftPM identity of a package URL: the last path component without its
/// `.git`, lowercased — the name `Package.resolved` pins are keyed by.
pub fn package_identity(url: &str) -> String {
    url.trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .trim_end_matches(".git")
        .to_lowercase()
}

/// An `XCSwiftPackageProductDependency`: one product of a package a target
/// imports and links.
#[derive(Clone)]
pub struct ProductDependency<'a> {
    id: String,
    dict: &'a Dictionary,
    project: &'a Project,
}

impl<'a> ProductDependency<'a> {
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The product's name, as the package spells it.
    pub fn product_name(&self) -> &str {
        self.dict.str("productName").unwrap_or_default()
    }

    /// The package reference the product belongs to.
    pub fn package(&self) -> Option<PackageReference<'a>> {
        self.project.package_reference(self.dict.str("package")?)
    }
}

/// A `PBXFileReference`: a path on disk, seen through its source tree.
#[derive(Clone)]
pub struct FileReference<'a> {
    id: String,
    dict: &'a Dictionary,
    project: &'a Project,
}

impl<'a> FileReference<'a> {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn path_setting(&self) -> Option<&str> {
        self.dict.str("path").or_else(|| self.dict.str("name"))
    }

    /// The file name, from the path, else the display name.
    pub fn file_name(&self) -> String {
        self.path_setting()
            .and_then(|p| Path::new(p).file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.path_setting().unwrap_or_default().to_owned())
    }

    pub fn source_tree(&self) -> &str {
        self.dict.str("sourceTree").unwrap_or("<group>")
    }

    /// `explicitFileType` wins over `lastKnownFileType`; with neither, the
    /// file name's extension decides.
    pub fn file_type(&self) -> FileType {
        let declared = self
            .dict
            .str("explicitFileType")
            .or_else(|| self.dict.str("lastKnownFileType"));
        FileType::from_pbx(declared, &self.file_name())
    }

    /// A localized resource group: the same resource in many locales. It is
    /// not a `PBXFileReference` but stands in the phases where one is expected.
    pub fn is_variant_group(&self) -> bool {
        self.dict.str("isa") == Some("PBXVariantGroup")
    }

    /// The children of a variant group: each locale's name and file on disk.
    /// Empty for a plain file reference.
    pub fn localizations(&self, locator: &Locator) -> Vec<(String, PathBuf)> {
        let Some(children) = self.dict.array("children") else {
            return Vec::new();
        };
        children
            .iter()
            .filter_map(|child| child.as_string())
            .filter_map(|id| {
                let dict = self.project.object(id)?;
                (dict.str("isa")? == "PBXFileReference").then_some(FileReference {
                    id: id.to_owned(),
                    dict,
                    project: self.project,
                })
            })
            .filter_map(|file| {
                let locale = file.dict.str("name")?;
                Some((locale.to_owned(), file.resolve(locator)?))
            })
            .collect()
    }

    /// The file on disk, resolved through the source tree. `None` for a tree
    /// the locator cannot name (a developer directory, a product directory
    /// that is not being built).
    pub fn resolve(&self, locator: &Locator) -> Option<PathBuf> {
        let raw = self.path_setting()?;
        let path = Path::new(raw);
        if path.is_absolute() {
            return Some(crate::paths::on_disk(&normalize(path)));
        }
        let base = match self.source_tree() {
            "SOURCE_ROOT" => self.project.src_root.clone(),
            "SDKROOT" => locator.sdk_root?.to_path_buf(),
            "BUILT_PRODUCTS_DIR" => locator.built_products?.to_path_buf(),
            "DEVELOPER_DIR" => locator.developer_dir?.to_path_buf(),
            // A group-relative path hangs off the group chain, which hangs off
            // SRCROOT. Every other tree is outside what a build reads here.
            "<group>" | "GROUP" => self.project.group_base(&self.id),
            _ => return None,
        };
        // The Mac that wrote the project answers its reference in any case.
        Some(crate::paths::on_disk(&normalize(&base.join(path))))
    }
}

/// What a build does with a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileType {
    Swift,
    C,
    Cxx,
    ObjC,
    ObjCxx,
    Metal,
    Assembly,
    Header,
    Framework,
    StaticLibrary,
    Dylib,
    XcFramework,
    AssetCatalog,
    /// An Icon Composer app icon: a folder of layers and the `icon.json`
    /// that stacks them, compiled by actool beside the asset catalogs.
    IconComposer,
    Plist,
    Bundle,
    /// A Mach interface definition. Not compiled: a build rule runs `mig` over
    /// it to write the C file and headers the phases then read.
    Mig,
    /// An intent definition. Not compiled as it stands: the Swift its classes
    /// are built from is generated before the target's Swift compiles.
    IntentDefinition,
    /// App bundle, app extension, app clip: a product, not an input.
    Product,
    Other,
}

impl FileType {
    fn from_pbx(declared: Option<&str>, name: &str) -> FileType {
        use FileType::*;
        match declared {
            Some("sourcecode.swift") => return Swift,
            Some("sourcecode.c.c" | "sourcecode.c.src") => return C,
            Some("sourcecode.cpp.cpp" | "sourcecode.cpp") => return Cxx,
            Some("sourcecode.c.objc") => return ObjC,
            Some("sourcecode.cpp.objcpp") => return ObjCxx,
            Some("sourcecode.metal") => return Metal,
            Some("sourcecode.asm") => return Assembly,
            Some("sourcecode.c.h" | "sourcecode.cpp.h") => return Header,
            Some("wrapper.framework") => return Framework,
            Some("archive.ar") => return StaticLibrary,
            Some("compiled.mach-o.dylib" | "published.extension.dylib") => return Dylib,
            Some("wrapper.xcframework") => return XcFramework,
            Some("folder.assetcatalog") => return AssetCatalog,
            Some("folder.iconcomposer.icon") => return IconComposer,
            Some("text.plist.xml" | "text.plist.info" | "text.plist.strings") => return Plist,
            Some(
                "wrapper.application"
                | "wrapper.app-extension"
                | "wrapper.application.appclip"
                | "published.extension.appex",
            ) => return Product,
            Some("wrapper.cfbundle" | "wrapper.plug-in" | "folder") => return Bundle,
            Some("sourcecode.mig") => return Mig,
            Some("file.intentdefinition" | "text.json.intentdefinition") => {
                return IntentDefinition
            }
            _ => {}
        }
        // Xcode infers the type from the extension when the file carries none.
        let extension = name.rsplit('.').next().unwrap_or_default();
        match extension {
            "swift" => Swift,
            "c" => C,
            "cpp" | "cc" | "cxx" => Cxx,
            "m" => ObjC,
            "mm" => ObjCxx,
            "metal" => Metal,
            "S" | "s" => Assembly,
            "h" | "hpp" | "hh" | "hxx" => Header,
            "framework" => Framework,
            "a" => StaticLibrary,
            "dylib" | "tbd" => Dylib,
            "xcframework" => XcFramework,
            "xcassets" => AssetCatalog,
            "icon" => IconComposer,
            "plist" | "xcprivacy" => Plist,
            "bundle" => Bundle,
            "defs" => Mig,
            "intentdefinition" => IntentDefinition,
            "app" | "appex" | "appclip" => Product,
            _ => Other,
        }
    }

    /// File kinds a compile step reads.
    pub fn is_compilable(self) -> bool {
        matches!(
            self,
            FileType::Swift
                | FileType::C
                | FileType::Cxx
                | FileType::ObjC
                | FileType::ObjCxx
                | FileType::Metal
                | FileType::Assembly
                | FileType::Mig
                // The Swift its classes are built from is generated, then compiled.
                | FileType::IntentDefinition
        )
    }

    /// The name a build rule matches this kind by, the mirror of `from_pbx`.
    pub fn pbx_name(self) -> &'static str {
        use FileType::*;
        match self {
            Swift => "sourcecode.swift",
            C => "sourcecode.c.c",
            Cxx => "sourcecode.cpp.cpp",
            ObjC => "sourcecode.c.objc",
            ObjCxx => "sourcecode.cpp.objcpp",
            Metal => "sourcecode.metal",
            Assembly => "sourcecode.asm",
            Header => "sourcecode.c.h",
            Framework => "wrapper.framework",
            StaticLibrary => "archive.ar",
            Dylib => "compiled.mach-o.dylib",
            XcFramework => "wrapper.xcframework",
            AssetCatalog => "folder.assetcatalog",
            IconComposer => "folder.iconcomposer.icon",
            Plist => "text.plist.xml",
            Bundle => "wrapper.cfbundle",
            Mig => "sourcecode.mig",
            IntentDefinition => "file.intentdefinition",
            Product => "wrapper.application",
            Other => "file",
        }
    }
}

/// The kind of a file that is not in the project at all: a build rule's
/// output, whose name is everything there is to go by.
pub fn file_type_of(path: &Path) -> FileType {
    let name = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    FileType::from_pbx(None, &name)
}

/// Packages are build inputs in their own right, not groups of loose files.
fn is_resource_package(path: &Path) -> bool {
    matches!(
        file_type_of(path),
        FileType::AssetCatalog
            | FileType::IconComposer
            | FileType::Bundle
            | FileType::Framework
            | FileType::XcFramework
            | FileType::Product
    ) || matches!(
        path.extension().and_then(|ext| ext.to_str()),
        Some(
            "atlas"
                | "scnassets"
                | "mlmodelc"
                | "xcstickers"
                | "docc"
                | "xcodeproj"
                | "xcworkspace"
        )
    )
}

fn is_synchronized_resource(path: &Path, kind: FileType) -> bool {
    !kind.is_compilable()
        && !matches!(
            kind,
            FileType::Header
                | FileType::Framework
                | FileType::StaticLibrary
                | FileType::Dylib
                | FileType::XcFramework
                | FileType::Product
        )
        && !matches!(
            path.extension().and_then(|ext| ext.to_str()),
            Some(
                "entitlements"
                    | "xcconfig"
                    | "pch"
                    | "modulemap"
                    | "docc"
                    | "xcodeproj"
                    | "xcworkspace"
                    | "xctestplan"
            )
        )
}

/// Walk synchronized groups without dismantling catalogs, bundles or explicit
/// folder references. Excluding a directory excludes all of its children.
fn synchronized_paths(dir: &Path, excluded: &[PathBuf], folders: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with('.'))
                || excluded.iter().any(|excluded| path.starts_with(excluded))
            {
                continue;
            }
            if path.is_dir() && !is_resource_package(&path) && !folders.contains(&path) {
                stack.push(path);
            } else {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

/// The strings of a key's array, empty when it names none.
fn strings(dict: &Dictionary, key: &str) -> Vec<String> {
    dict.array(key)
        .unwrap_or_default()
        .iter()
        .filter_map(|value| value.as_string())
        .map(|name| name.to_owned())
        .collect()
}

/// A `PBXBuildRule`: the script a target says builds a kind of file.
pub struct Rule<'a> {
    dict: &'a Dictionary,
}

impl Rule<'_> {
    /// The kind of file the rule takes, spelled as the project spells it.
    pub fn file_type(&self) -> &str {
        self.dict.str("fileType").unwrap_or_default()
    }

    /// How the rule builds. Every rule a project writes by hand is a script.
    pub fn compiler_spec(&self) -> &str {
        self.dict.str("compilerSpec").unwrap_or_default()
    }

    pub fn script(&self) -> &str {
        self.dict.str("script").unwrap_or_default()
    }

    /// The files the rule promises to write, with their variables unexpanded.
    pub fn output_files(&self) -> Vec<String> {
        self.dict
            .array("outputFiles")
            .unwrap_or_default()
            .iter()
            .filter_map(|value| value.as_string())
            .map(str::to_owned)
            .collect()
    }
}

/// One source file of a sources phase.
pub struct Source {
    pub path: PathBuf,
    pub kind: FileType,
    /// `COMPILER_FLAGS`: the flags the project adds to this source's compile.
    /// A CocoaPods source that speaks manual reference counting carries
    /// `-fno-objc-arc` here, and it gives way to the target's ARC setting -
    /// Xcode appends the file's own flags, so they answer last.
    pub compiler_flags: Vec<String>,
}

/// What a package reference requires of its package: a version range, a
/// branch, a commit, or a directory on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Requirement {
    Exact(String),
    UpToNextMajor(String),
    UpToNextMinor(String),
    Branch(String),
    Revision(String),
    /// A local package: the directory it lives in, relative to the project.
    Path(String),
    AnyVersion,
}

impl Requirement {
    /// The requirement a package reference declares. A reference with no
    /// `requirement` dictionary is a local package, and its `relativePath` is
    /// the whole of it.
    fn of(dict: &Dictionary) -> Requirement {
        let Some(requirement) = dict.dict("requirement") else {
            return match dict.str("relativePath") {
                Some(path) => Requirement::Path(path.to_owned()),
                None => Requirement::AnyVersion,
            };
        };
        let text = |key: &str| requirement.str(key).unwrap_or_default().to_owned();
        match requirement.str("kind").unwrap_or_default() {
            "exactVersion" => Requirement::Exact(text("version")),
            "upToNextMinorVersion" => Requirement::UpToNextMinor(text("minimumVersion")),
            "branch" => Requirement::Branch(text("branch")),
            "revision" => Requirement::Revision(text("revision")),
            _ => {
                // `upToNextMajorVersion` is what a reference with a version
                // floor means; a kind this reader does not know, with no floor
                // to read, asks for the latest release.
                let minimum = text("minimumVersion");
                if minimum.is_empty() {
                    Requirement::AnyVersion
                } else {
                    Requirement::UpToNextMajor(minimum)
                }
            }
        }
    }
}

/// One entry of a frameworks phase.
#[derive(Debug, PartialEq, Eq)]
pub enum Link {
    /// A system framework, linked by name with `-framework`.
    Framework {
        name: String,
        weak: bool,
    },
    StaticLibrary(PathBuf),
    Dylib(PathBuf),
    XcFramework(PathBuf),
    /// A product of a Swift package, linked from the package's build.
    Package {
        name: String,
    },
}

/// One entry of a resources phase.
pub struct Resource {
    pub path: PathBuf,
    pub kind: FileType,
    /// The locale of a variant group's file: Xcode copies it into the
    /// bundle's `<locale>.lproj` directory, not beside the executable.
    pub locale: Option<String>,
}

/// One shell script phase.
pub struct Script {
    pub name: String,
    pub script: String,
    pub input_files: Vec<String>,
    pub output_files: Vec<String>,
    pub always_out_of_date: bool,
}

/// Parse an `.xcconfig` file into build settings.
///
/// Settings are read in file order, `#include`/`#import` lines pull another
/// file in at that point (so later assignments win), `//` opens a comment to
/// the end of the line, a trailing `\` continues a value on the next line, and
/// a conditional assignment (`KEY[sdk=iphoneos*] = …`) is read when every one
/// of its conditions names this build. `sdk` names the SDK the build reads,
/// lowercase, as `PLATFORM_NAME` carries it.
pub fn parse_xcconfig(
    path: &Path,
    out: &mut Dictionary,
    visited: &mut Vec<PathBuf>,
    sdk: &str,
) -> Result<()> {
    let path = path
        .canonicalize()
        .map_err(|e| Error::msg(format!("cannot read {}: {e}", path.display())))?;
    if visited.contains(&path) {
        return Ok(());
    }
    visited.push(path.clone());

    let text = std::fs::read_to_string(&path)
        .map_err(|e| Error::msg(format!("cannot read {}: {e}", path.display())))?;
    let mut logical = String::new();
    for line in text.lines() {
        let line = line.trim_end();
        if let Some(rest) = line.strip_suffix('\\') {
            logical.push_str(rest);
            continue;
        }
        logical.push_str(line);

        let joined = std::mem::take(&mut logical);
        let joined = joined.trim();
        // `//` opens a comment anywhere on the line, not only at its start:
        // `ENABLE_BITCODE = NO // no idea why` sets the value to `NO`.
        let line = match joined.find("//") {
            Some(at) => joined[..at].trim_end(),
            None => joined,
        };
        if line.is_empty() {
            continue;
        }
        // A `?` suffix marks the include optional. One app's configs include a
        // developer's private `User.xcconfig`, which no checkout carries.
        let include = line
            .strip_prefix("#include?")
            .map(|rest| (rest, true))
            .or_else(|| line.strip_prefix("#import?").map(|rest| (rest, true)))
            .or_else(|| line.strip_prefix("#include").map(|rest| (rest, false)))
            .or_else(|| line.strip_prefix("#import").map(|rest| (rest, false)));
        if let Some((rest, optional)) = include {
            let included = rest.trim().trim_matches('"').trim_matches('\'');
            let included = path
                .parent()
                .unwrap_or(Path::new("."))
                .join(included.replace('\\', "/"));
            if optional && !included.exists() {
                continue;
            }
            parse_xcconfig(&included, out, visited, sdk)?;
            continue;
        }
        // The `=` that assigns the value is the first one outside the
        // brackets: a conditional key carries an `=` of its own inside
        // `[sdk=iphoneos*]`, and splitting there loses both the key and the
        // condition.
        let Some((key, value)) = split_assignment(line) else {
            continue;
        };
        // A conditional assignment, `KEY[sdk=iphoneos*] = value`, belongs to
        // the build its conditions name. MediaRTC chooses the Rust target
        // of the device SDK this way; the simulator's lines stay unread.
        let (key, conditions) = split_conditions(key.trim());
        if !conditions_apply(&conditions, sdk) {
            continue;
        }
        // A trailing `;` ends the line; it is punctuation, not part of the
        // value. `GCC_C_LANGUAGE_STANDARD = gnu11;` means `gnu11`, and passing
        // the semicolon through asks the compiler for a `-std=gnu11` it does
        // not have.
        //
        // An empty value clears the setting; recording it as empty is what a
        // merge needs.
        let value = value.trim().trim_end_matches(';').trim_end();
        out.insert(key.to_owned(), Value::from(value));
    }
    Ok(())
}

/// Split an assignment at the `=` that opens its value: the first one
/// outside the brackets, so `KEY[sdk=iphoneos*] = yes` keeps its key, its
/// condition and its value apart.
fn split_assignment(line: &str) -> Option<(&str, &str)> {
    let mut depth = 0usize;
    for (at, c) in line.char_indices() {
        match c {
            '[' => depth += 1,
            ']' => depth = depth.saturating_sub(1),
            '=' if depth == 0 => return Some((&line[..at], &line[at + 1..])),
            _ => {}
        }
    }
    None
}

/// Split `KEY[sdk=iphoneos*][arch=arm64]` into the key and the conditions
/// written between its brackets.
fn split_conditions(key: &str) -> (&str, Vec<&str>) {
    match key.find('[') {
        None => (key.trim(), Vec::new()),
        Some(at) => {
            let conditions = key[at..]
                .split(['[', ']'])
                .map(str::trim)
                .filter(|condition| !condition.is_empty())
                .collect();
            (key[..at].trim(), conditions)
        }
    }
}

/// One layer of settings with its conditional keys read: an assignment
/// whose conditions name this build stands for its key, over the layer's
/// unconditional one and over a less specific condition's, and one whose
/// conditions name another build is gone.
fn resolve_conditional_keys(layer: &Dictionary, sdk: &str) -> Dictionary {
    let mut out = Dictionary::new();
    let mut conditional: Vec<(usize, &str, &Value)> = Vec::new();
    for (key, value) in layer {
        let (base, conditions) = split_conditions(key);
        if conditions.is_empty() {
            out.insert(key.clone(), value.clone());
        } else if conditions_apply(&conditions, sdk) {
            conditional.push((conditions.len(), base, value));
        }
    }
    conditional.sort_by_key(|(specificity, ..)| *specificity);
    for (_, base, value) in conditional {
        out.insert(base.to_owned(), value.clone());
    }
    out
}

/// Whether every condition of an assignment holds for this build. The SDK
/// condition names the platform the build builds for, read as a glob; the
/// architecture condition names the one architecture the build compiles. A
/// condition of anything else names a build this system does not run, so the
/// assignment is not read.
fn conditions_apply(conditions: &[&str], sdk: &str) -> bool {
    conditions
        .iter()
        .all(|condition| match condition.split_once('=') {
            Some(("sdk", patterns)) => patterns
                .split('|')
                .any(|pattern| glob_matches(pattern.trim(), sdk)),
            Some(("arch", patterns)) => patterns
                .split('|')
                .any(|pattern| glob_matches(pattern.trim(), "arm64")),
            _ => false,
        })
}

/// Whether an `fnmatch(3)` pattern of a source-file-names setting names
/// `path`: its file name, the whole path, or the path's last few
/// components - a pattern written relative to the project's folder,
/// `SignalTests/Assets/input_video.mp4`, names the file wherever the
/// project sits.
fn file_name_matches(pattern: &str, path: &Path) -> bool {
    let text = path.to_string_lossy();
    if fnmatch(pattern, &text) {
        return true;
    }
    text.match_indices('/')
        .any(|(at, _)| fnmatch(pattern, &text[at + 1..]))
}

/// `fnmatch(3)` with `FNM_PATHNAME`: `*` and `?` stand for characters
/// other than `/`, and `[...]` for one of a set.
fn fnmatch(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    fn go(p: &[char], t: &[char]) -> bool {
        match p.first() {
            None => t.is_empty(),
            Some('*') => (0..=t.len())
                .take_while(|&n| n == 0 || t[n - 1] != '/')
                .any(|n| go(&p[1..], &t[n..])),
            Some('?') => t.first().is_some_and(|c| *c != '/') && go(&p[1..], &t[1..]),
            Some('[') => {
                let Some(close) = p.iter().skip(1).position(|c| *c == ']').map(|i| i + 1) else {
                    return t.first() == Some(&'[') && go(&p[1..], &t[1..]);
                };
                let Some(c) = t.first() else { return false };
                let set = &p[1..close];
                let (negated, set) = match set.first() {
                    Some('!' | '^') => (true, &set[1..]),
                    _ => (false, set),
                };
                let mut found = false;
                let mut i = 0;
                while i < set.len() {
                    if i + 2 < set.len() && set[i + 1] == '-' {
                        found |= set[i] <= *c && *c <= set[i + 2];
                        i += 3;
                    } else {
                        found |= set[i] == *c;
                        i += 1;
                    }
                }
                found != negated && *c != '/' && go(&p[close + 1..], &t[1..])
            }
            Some(literal) => t.first() == Some(literal) && go(&p[1..], &t[1..]),
        }
    }
    go(&p, &t)
}

/// Whether a glob from a condition — `iphoneos*` — names this SDK. The `*`
/// stands for any run of characters.
fn glob_matches(pattern: &str, text: &str) -> bool {
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or_default();
    let mut rest = match text.strip_prefix(first) {
        Some(rest) => rest,
        None => return false,
    };
    for part in parts {
        let at = match rest.find(part) {
            Some(at) => at,
            None => return false,
        };
        rest = &rest[at + part.len()..];
    }
    !pattern.contains('*') || rest.is_empty() || pattern.ends_with('*')
}

/// Where a CopyFiles phase puts its files inside the bundle. The spec names a
/// standard folder and `dstPath` hangs below it, which is how an app extension
/// (spec 13) lands in `PlugIns` and a framework (7/10) in `Frameworks`. Spec
/// 16 is the products directory, which for a bundled product is the bundle
/// root itself, so foundation extensions reach it through their `dstPath`.
pub fn copy_destination(dst_path: &str, subfolder_spec: i64) -> String {
    let base = match subfolder_spec {
        // An absolute `dstPath` is the destination, taken whole.
        0 => return dst_path.to_owned(),
        1 | 6 | 15 | 16 => "",
        13 => "PlugIns",
        7 | 10 => "Frameworks",
        11 => "SharedSupport",
        12 => "Applications",
        14 => "Scripts",
        19 => "Watch",
        _ => "",
    };
    match (base.is_empty(), dst_path.is_empty()) {
        (true, _) => dst_path.to_owned(),
        (false, true) => base.to_owned(),
        (false, false) => format!("{base}/{dst_path}"),
    }
}

/// The directories one workspace's `contents.xcworkspacedata` lists: each
/// FileRef resolved against the workspace's own directory. Xcode opens a
/// workspace's members beside its project: a CocoaPods project's own
/// `.xcodeproj` and `Pods/Pods.xcodeproj`.
pub fn workspace_members(workspace: &Path) -> Vec<PathBuf> {
    let Ok(text) = std::fs::read_to_string(workspace.join("contents.xcworkspacedata")) else {
        return Vec::new();
    };
    let base = workspace.parent().unwrap_or(Path::new("."));
    let mut members = Vec::new();
    for location in text
        .split("location = \"")
        .skip(1)
        .filter_map(|rest| rest.split('"').next())
    {
        for prefix in ["group:", "container:"] {
            if let Some(path) = location.strip_prefix(prefix) {
                let path = crate::paths::on_disk(&normalize(&base.join(path)));
                if path.is_dir() {
                    members.push(path);
                }
            }
        }
    }
    members
}

/// The `.xcodeproj` a build opened as a workspace runs in. Xcode builds the
/// member its scheme names: the command carries `-scheme` (or `-target`), and
/// the project that defines it is the one that builds. With neither, it is the
/// member that carries an app target — the app a build installs, not the
/// `Pods` project CocoaPods places beside it, whose targets a build of the app
/// reaches through a dependency and never as its own.
pub fn project_in_workspace(
    workspace: &Path,
    scheme: Option<&str>,
    target: Option<&str>,
) -> Result<PathBuf> {
    let mut projects: Vec<(PathBuf, Project)> = Vec::new();
    for member in workspace_members(workspace) {
        // A member that is no project — a package directory Xcode builds as a
        // graph of its own — answers no scheme of the workspace.
        if let Ok(project) = Project::open(&member) {
            projects.push((member, project));
        }
    }
    let named = projects.iter().find(|(_, project)| {
        scheme.is_some_and(|scheme| project.schemes().iter().any(|s| s == scheme))
            || target.is_some_and(|target| project.target(target).is_some())
    });
    if let Some((path, _)) = named {
        return Ok(path.clone());
    }
    if scheme.is_none() && target.is_none() {
        if let Some((path, _)) = projects
            .iter()
            .find(|(_, project)| project.targets().iter().any(|t| t.is_app()))
        {
            return Ok(path.clone());
        }
        if let Some((path, _)) = projects.first() {
            return Ok(path.clone());
        }
    }
    Err(Error::msg(format!(
        "{} names no project to build: a workspace builds the .xcodeproj \
         whose scheme the command names",
        workspace.display()
    )))
}

/// Lexically normalise a path: drop `.` segments and resolve `..` segments
/// against the names in front of them, without touching the filesystem.
/// A path that normalises to nothing is the current directory.
pub fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        return PathBuf::from(".");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plistx::dict_of;

    /// A project in the shape one app uses: a legacy Ninja target, an aggregate,
    /// and an app whose dependency is a target of a nested project.
    const SUBPROJECT: &str = r#"// !$*UTF8*$!
{
	archiveVersion = 1;
	classes = {};
	objectVersion = 50;
	objects = {
		AA01 /* Project object */ = {
			isa = PBXProject;
			attributes = {};
			buildConfigurationList = AA10;
			compatibilityVersion = "Xcode 9.0";
			developmentRegion = en;
			hasScannedForEncodings = 0;
			knownRegions = (en);
			mainGroup = AA20;
			projectDirPath = "";
			projectRoot = "";
			targets = (AA02, AA03, AA04);
		};
		AA02 = {
			isa = PBXLegacyTarget;
			buildArgumentsString = "$(NINJA_TARGETS)";
			buildPhases = ();
			buildToolPath = "$(SRCROOT)/app/xcode-ninja.sh";
			buildWorkingDirectory = "$(MESON_BUILD_DIR)";
			dependencies = ();
			name = Ninja;
			passBuildSettingsInEnvironment = 1;
			productName = Ninja;
		};
		AA03 = {
			isa = PBXAggregateTarget;
			buildPhases = ();
			dependencies = ();
			name = "Shell pre";
			productName = "Shell pre";
		};
		AA04 = {
			isa = PBXNativeTarget;
			buildPhases = ();
			dependencies = (AA05, AA07);
			name = Shell;
			productName = Shell;
			productType = "com.apple.product-type.application";
		};
		AA05 = {
			isa = PBXTargetDependency;
			name = libarchive;
			targetProxy = AA06;
		};
		AA06 = {
			isa = PBXContainerItemProxy;
			containerPortal = AA09 /* libarchive.xcodeproj */;
			proxyType = 1;
			remoteGlobalIDString = BB01;
			remoteInfo = libarchive;
		};
		AA07 = {
			isa = PBXTargetDependency;
			target = AA03 /* Shell pre */;
			targetProxy = AA08;
		};
		AA08 = {
			isa = PBXContainerItemProxy;
			containerPortal = AA01 /* Project object */;
			proxyType = 1;
			remoteInfo = "Shell pre";
		};
		AA09 = {
			isa = PBXFileReference;
			lastKnownFileType = "wrapper.pb-project";
			name = libarchive.xcodeproj;
			path = deps/libarchive.xcodeproj;
			sourceTree = SOURCE_ROOT;
		};
		AA10 = {
			isa = XCConfigurationList;
			buildConfigurations = (AA11);
			defaultConfigurationName = Release;
		};
		AA11 = {
			isa = XCBuildConfiguration;
			buildSettings = {
				MESON_BUILD_DIR = "$(CONFIGURATION_BUILD_DIR)/meson";
				NINJA_STYLE = "${MESON_BUILD_DIR}/p";
				NINJA_TARGETS = ("libcore.a", libfs.a, libcore_emu.a);
			};
			name = Release;
		};
		AA20 = {isa = PBXGroup; children = (); sourceTree = "<group>"; };
	};
	rootObject = AA01;
}
"#;

    /// A project that uses a Swift package: a remote reference, a product the
    /// app imports, and the frameworks entry that links it.
    const PACKAGES: &str = r#"// !$*UTF8*$!
{
	archiveVersion = 1;
	classes = {};
	objectVersion = 56;
	objects = {
		AA01 = {
			isa = PBXProject;
			attributes = {};
			buildConfigurationList = AA10;
			compatibilityVersion = "Xcode 14.0";
			developmentRegion = en;
			hasScannedForEncodings = 0;
			knownRegions = (en);
			mainGroup = AA20;
			packageProductDependencies = (AA30);
			packageReferences = (AA50);
			projectDirPath = "";
			projectRoot = "";
			targets = (AA02);
		};
		AA02 = {
			isa = PBXNativeTarget;
			buildConfigurationList = AA10;
			buildPhases = (AA40, AA41);
			dependencies = ();
			name = App;
			packageProductDependencies = (AA30);
			productName = App;
			productReference = AA60;
			productType = "com.apple.product-type.application";
		};
		AA30 = {
			isa = XCSwiftPackageProductDependency;
			productName = BitCollections;
			package = AA50;
		};
		AA40 = {isa = PBXSourcesBuildPhase; files = (); };
		AA41 = {isa = PBXFrameworksBuildPhase; files = (BB02); };
		AA50 = {
			isa = XCRemoteSwiftPackageReference;
			repositoryURL = "https://github.com/apple/swift-collections";
			requirement = {
				kind = upToNextMajorVersion;
				minimumVersion = 1.1.4;
			};
		};
		AA60 = {
			isa = PBXFileReference;
			explicitFileType = wrapper.application;
			includeInIndex = 0;
			path = App.app;
			sourceTree = BUILT_PRODUCTS_DIR;
		};
		AA10 = {
			isa = XCConfigurationList;
			buildConfigurations = (AA11);
			defaultConfigurationName = Release;
		};
		AA11 = {
			isa = XCBuildConfiguration;
			buildSettings = {};
			name = Release;
		};
		AA20 = {isa = PBXGroup; children = (); sourceTree = "<group>"; };
		BB02 = {isa = PBXBuildFile; productRef = AA30; };
	};
	rootObject = AA01;
}
"#;

    #[test]
    fn package_products_import_and_link() {
        let project =
            Project::parse(PACKAGES, Path::new("Packages.xcodeproj/project.pbxproj")).unwrap();
        let target = project.app_target().unwrap();
        let settings = target.settings_with(None, None, None, None).unwrap();
        assert_eq!(
            target.links(&settings),
            [Link::Package {
                name: "BitCollections".to_owned()
            }]
        );
        let products = target.product_dependencies();
        assert_eq!(products.len(), 1);
        assert_eq!(products[0].product_name(), "BitCollections");
        let package = products[0].package().unwrap();
        assert_eq!(
            package.repository_url(),
            Some("https://github.com/apple/swift-collections")
        );
        assert_eq!(package.identity().as_deref(), Some("swift-collections"));
        assert_eq!(
            package.requirement(),
            Requirement::UpToNextMajor("1.1.4".to_owned())
        );
    }

    /// One app target declares no `packageProductDependencies` of its
    /// own: Xcode keeps its products as `productRef`s on the frameworks
    /// entries. A target read only through the declared array opens no package
    /// and imports nothing.
    #[test]
    fn a_package_product_on_a_frameworks_entry_is_a_dependency() {
        let text = PACKAGES.replace(
            "\t\t\tname = App;\n\t\t\tpackageProductDependencies = (AA30);",
            "\t\t\tname = App;",
        );
        let project =
            Project::parse(&text, Path::new("Packages.xcodeproj/project.pbxproj")).unwrap();
        let target = project.app_target().unwrap();

        assert!(
            target.dict.array("packageProductDependencies").is_none(),
            "the target declares no products"
        );
        let products = target.product_dependencies();
        assert_eq!(products.len(), 1, "the frameworks entry names it");
        assert_eq!(products[0].product_name(), "BitCollections");
        assert_eq!(
            products[0].package().unwrap().repository_url(),
            Some("https://github.com/apple/swift-collections")
        );
    }

    /// A target that builds a Mach interface definition with a script rule,
    /// the way one app's library does.
    const RULES: &str = r#"// !$*UTF8*$!
{
	archiveVersion = 1;
	classes = {};
	objectVersion = 50;
	objects = {
		AA01 = {
			isa = PBXProject;
			attributes = {};
			buildConfigurationList = AA10;
			compatibilityVersion = "Xcode 9.0";
			developmentRegion = en;
			hasScannedForEncodings = 0;
			knownRegions = (en);
			mainGroup = AA20;
			projectDirPath = "";
			projectRoot = "";
			targets = (AA02);
		};
		AA02 = {
			isa = PBXNativeTarget;
			buildConfigurationList = AA10;
			buildPhases = (AA30);
			buildRules = (AA40);
			dependencies = ();
			name = App;
			productName = App;
			productReference = AA50;
			productType = "com.apple.product-type.library.static";
		};
		AA30 = {
			isa = PBXSourcesBuildPhase;
			buildActionMask = 2147483647;
			files = (AA32, AA33);
			runOnlyForDeploymentPostprocessing = 0;
		};
		AA32 = {isa = PBXBuildFile; fileRef = AA60 /* mach_exc.defs */; settings = {ATTRIBUTES = (Server, ); }; };
		AA33 = {isa = PBXBuildFile; fileRef = AA61 /* hook.c */; };
		AA40 = {
			isa = PBXBuildRule;
			compilerSpec = com.apple.compilers.proxy.script;
			fileType = sourcecode.mig;
			inputFiles = ();
			isEditable = 1;
			outputFiles = (
				"$(DERIVED_FILE_DIR)/mach_excServer.h",
				"$(DERIVED_FILE_DIR)/mach_excServer.c",
			);
			script = "mig -sheader \"$DERIVED_FILE_DIR/mach_excServer.h\" \"$SCRIPT_INPUT_FILE\"\n";
		};
		AA50 = {isa = PBXFileReference; explicitFileType = archive.ar; path = libApp.a; sourceTree = BUILT_PRODUCTS_DIR; };
		AA60 = {isa = PBXFileReference; lastKnownFileType = sourcecode.mig; name = mach_exc.defs; path = usr/include/mach/mach_exc.defs; sourceTree = DEVELOPER_DIR; };
		AA61 = {isa = PBXFileReference; lastKnownFileType = sourcecode.c.c; path = hook.c; sourceTree = SOURCE_ROOT; };
		AA10 = {isa = XCConfigurationList; buildConfigurations = (AA11); defaultConfigurationIsVisible = 0; defaultConfigurationName = Release; };
		AA11 = {isa = XCBuildConfiguration; buildSettings = {PRODUCT_NAME = App; }; name = Release; };
		AA20 = {isa = PBXGroup; children = (); sourceTree = "<group>"; };
	};
	rootObject = AA01;
}
"#;

    /// A project that puts an intent definition, a variant group, in a sources
    /// phase: one file in many locales.
    const VARIANTS: &str = r#"// !$*UTF8*$!
{
	archiveVersion = 1;
	classes = {};
	objectVersion = 56;
	objects = {
		AA01 = {
			isa = PBXProject;
			attributes = {};
			buildConfigurationList = AA10;
			compatibilityVersion = "Xcode 14.0";
			developmentRegion = en;
			hasScannedForEncodings = 0;
			knownRegions = (en, Base);
			mainGroup = AA20;
			projectDirPath = "";
			projectRoot = "";
			targets = (AA02);
		};
		AA02 = {
			isa = PBXNativeTarget;
			buildConfigurationList = AA10;
			buildPhases = (AA30);
			dependencies = ();
			name = App;
			productName = App;
			productReference = AA50;
			productType = "com.apple.product-type.application";
		};
		AA30 = {
			isa = PBXSourcesBuildPhase;
			buildActionMask = 2147483647;
			files = (AA32);
			runOnlyForDeploymentPostprocessing = 0;
		};
		AA32 = {isa = PBXBuildFile; fileRef = AA70 /* Intent.intentdefinition */; };
		AA50 = {isa = PBXFileReference; explicitFileType = wrapper.application; path = App.app; sourceTree = BUILT_PRODUCTS_DIR; };
		AA70 = {
			isa = PBXVariantGroup;
			children = (AA71, AA72);
			name = Intent.intentdefinition;
			sourceTree = "<group>";
		};
		AA71 = {isa = PBXFileReference; lastKnownFileType = file.intentdefinition; name = Base; path = Base.lproj/Intent.intentdefinition; sourceTree = "<group>"; };
		AA72 = {isa = PBXFileReference; lastKnownFileType = file.intentdefinition; name = en; path = en.lproj/Intent.intentdefinition; sourceTree = "<group>"; };
		AA10 = {isa = XCConfigurationList; buildConfigurations = (AA11); defaultConfigurationIsVisible = 0; defaultConfigurationName = Release; };
		AA11 = {isa = XCBuildConfiguration; buildSettings = {PRODUCT_NAME = App; }; name = Release; };
		AA20 = {isa = PBXGroup; children = (AA80 /* Widget */); sourceTree = "<group>"; };
		AA80 = {isa = PBXGroup; children = (AA90 /* Intent */); path = Widget; sourceTree = "<group>"; };
		AA90 = {isa = PBXGroup; children = (AA70 /* Intent.intentdefinition */); path = Intent; sourceTree = "<group>"; };
	};
	rootObject = AA01;
}
"#;

    #[test]
    fn a_build_rule_builds_the_file_of_its_kind() {
        let project =
            Project::parse(RULES, Path::new("/p/Rules.xcodeproj/project.pbxproj")).expect("parses");
        let target = project.target("App").expect("App");

        let rule = target.rule_for(FileType::Mig).expect("the mig rule");
        assert_eq!(rule.compiler_spec(), "com.apple.compilers.proxy.script");
        assert_eq!(
            rule.output_files(),
            [
                "$(DERIVED_FILE_DIR)/mach_excServer.h".to_owned(),
                "$(DERIVED_FILE_DIR)/mach_excServer.c".to_owned(),
            ]
        );
        assert!(target.rule_for(FileType::C).is_none(), "hook.c is compiled");

        // The definition lives in the developer directory, and the rule's
        // input is a source of the sources phase.
        let settings = target
            .settings_with(None, None, None, Some(Path::new("/dev")))
            .expect("settings");
        let sources: Vec<(PathBuf, FileType)> = target
            .sources(&settings)
            .into_iter()
            .map(|source| (source.path, source.kind))
            .collect();
        assert_eq!(
            sources,
            [
                (
                    PathBuf::from("/dev/usr/include/mach/mach_exc.defs"),
                    FileType::Mig
                ),
                (PathBuf::from("/p/hook.c"), FileType::C),
            ]
        );
    }

    #[test]
    fn a_source_that_is_a_variant_group_compiles_its_base() {
        let project =
            Project::parse(VARIANTS, Path::new("/p/V.xcodeproj/project.pbxproj")).expect("parses");
        let target = project.target("App").expect("App");

        // The sources phase names the group, not a locale. The definition is
        // compiled once, from its Base localization.
        let sources: Vec<(PathBuf, FileType)> = target
            .sources(&settings(Dictionary::new()))
            .into_iter()
            .map(|source| (source.path, source.kind))
            .collect();
        assert_eq!(
            sources,
            [(
                PathBuf::from("/p/Widget/Intent/Base.lproj/Intent.intentdefinition"),
                FileType::IntentDefinition
            )],
            "the group yields its Base localization, once"
        );
    }

    #[test]
    fn legacy_targets_run_their_tool_in_their_directory() {
        let project = Project::parse(SUBPROJECT, Path::new("/p/T.xcodeproj/project.pbxproj"))
            .expect("parses");
        let ninja = project.target("Ninja").expect("Ninja");
        assert_eq!(ninja.kind(), TargetKind::Legacy);
        assert_eq!(
            project.target("Shell pre").expect("aggregate").kind(),
            TargetKind::Aggregate
        );
        assert_eq!(
            project.target("Shell").expect("Shell").kind(),
            TargetKind::App
        );

        let settings = ninja
            .settings_with(
                Some("Release"),
                None,
                Some(Path::new("/out/Release-iphoneos")),
                None,
            )
            .expect("settings");
        let tool = ninja.build_tool(&settings).expect("tool");
        assert_eq!(tool.program, Path::new("/p/app/xcode-ninja.sh"));
        assert_eq!(tool.arguments, ["libcore.a", "libfs.a", "libcore_emu.a"]);
        assert_eq!(
            tool.working_directory,
            Path::new("/out/Release-iphoneos/meson"),
            "buildWorkingDirectory expands through the settings"
        );
        assert!(tool.pass_settings_in_environment);

        let env = settings.environment();
        assert_eq!(env["SRCROOT"], "/p");
        assert_eq!(env["MESON_BUILD_DIR"], "/out/Release-iphoneos/meson");
        assert_eq!(
            env["NINJA_STYLE"], "/out/Release-iphoneos/meson/p",
            "a `${{}}` reference expands as `$()` does"
        );
        assert_eq!(env["TARGET_NAME"], "Ninja");
    }

    #[test]
    fn dependencies_name_targets_and_nested_projects() {
        let project = Project::parse(SUBPROJECT, Path::new("/p/T.xcodeproj/project.pbxproj"))
            .expect("parses");
        let app = project.target("Shell").expect("Shell");
        assert_eq!(
            app.dependencies(),
            [
                Dependency::Project {
                    project: PathBuf::from("/p/deps/libarchive.xcodeproj"),
                    target: "libarchive".to_owned(),
                },
                Dependency::Target("AA03".to_owned()),
            ]
        );
        assert_eq!(app.dependency_names(), ["libarchive", "Shell pre"]);
    }

    #[test]
    fn assembly_compiles_and_tbd_files_link() {
        assert!(FileType::from_pbx(Some("sourcecode.asm"), "x.s").is_compilable());
        assert!(FileType::from_pbx(None, "setjmp.S").is_compilable());
        assert_eq!(FileType::from_pbx(None, "libresolv.tbd"), FileType::Dylib);
    }

    #[test]
    fn an_intent_definition_is_compiled_as_generated_swift() {
        let kind = FileType::from_pbx(Some("file.intentdefinition"), "Intent.intentdefinition");
        assert_eq!(kind, FileType::IntentDefinition);
        assert_eq!(FileType::from_pbx(None, "Intent.intentdefinition"), kind);
        // The sources phase has it to compile, as the generated Swift.
        assert!(kind.is_compilable());
        assert_eq!(kind.pbx_name(), "file.intentdefinition");
    }

    #[test]
    fn xcconfig_comments_end_the_line() {
        let dir = std::env::temp_dir().join(format!("xtool-xcconfig-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let file = dir.join("a.xcconfig");
        std::fs::write(
            &file,
            "ENABLE_BITCODE = NO // no idea why\n#include \"b.xcconfig\" // from here\nOTHER_CFLAGS = -DA\nGCC_C_LANGUAGE_STANDARD = gnu11;\n",
        )
        .expect("write");
        std::fs::write(dir.join("b.xcconfig"), "SDKROOT = iphoneos // sdk\n").expect("write");
        let mut out = Dictionary::new();
        parse_xcconfig(&file, &mut out, &mut Vec::new(), "iphoneos").expect("parses");
        assert_eq!(out.str("ENABLE_BITCODE"), Some("NO"));
        assert_eq!(out.str("OTHER_CFLAGS"), Some("-DA"));
        assert_eq!(out.str("SDKROOT"), Some("iphoneos"), "included through");
        assert_eq!(out.str("GCC_C_LANGUAGE_STANDARD"), Some("gnu11"), "no ;");
        std::fs::remove_dir_all(&dir).expect("clean");
    }

    #[test]
    fn copy_destinations_name_the_standard_folders() {
        assert_eq!(
            copy_destination("/usr/share/man/man1/", 0),
            "/usr/share/man/man1/"
        );
        assert_eq!(copy_destination("", 13), "PlugIns");
        assert_eq!(copy_destination("", 16), "", "products dir is the bundle");
        assert_eq!(copy_destination("Assets", 1), "Assets");
        assert_eq!(copy_destination("", 6), "");
    }

    #[test]
    fn words_split_setting_lists() {
        assert_eq!(shell_words("a b\tc"), ["a", "b", "c"]);
        assert_eq!(shell_words("\"/a b\" /c"), ["/a b", "/c"]);
        assert_eq!(shell_words("   "), Vec::<String>::new());
    }

    #[test]
    fn a_backslash_keeps_a_settings_space_in_its_word() {
        assert_eq!(
            setting_words(r"$(PROJECT_DIR)/Dynamic\ Libraries /b"),
            ["$(PROJECT_DIR)/Dynamic Libraries", "/b"]
        );
        assert_eq!(setting_words(r#"FOO=\"bar\" '\x'"#), [r#"FOO="bar""#, "x"]);
        for word in ["a b", r#"q"uote"#, r"back\slash", ""] {
            assert_eq!(setting_words(&escape_word(word)), [word]);
        }
    }

    #[test]
    fn an_inherited_word_with_a_space_stays_one_word() {
        let project = dict_of(|d| {
            d.insert(
                "FRAMEWORK_SEARCH_PATHS".to_owned(),
                Value::from(vec![Value::from(r"/p/Dynamic\ Libraries")]),
            );
        });
        let target = dict_of(|d| {
            d.insert(
                "FRAMEWORK_SEARCH_PATHS".to_owned(),
                Value::from(vec![
                    Value::from("$(inherited)"),
                    Value::from(r#""/q/a b""#),
                ]),
            );
        });
        let merged = merge_layers([&project, &target]);
        assert_eq!(
            words(merged.get("FRAMEWORK_SEARCH_PATHS").unwrap()),
            ["/p/Dynamic Libraries", "/q/a b"]
        );
    }

    /// A project of Xcode 16's shape: the app compiles its whole `Folder`,
    /// less the two paths its exception set removes, and the extension —
    /// which lists no synced folder — compiles the one file its exception
    /// set for it puts into the extension's membership.
    const SYNCED: &str = r#"
// !$*UTF8*$!
{
	archiveVersion = 1;
	classes = {};
	objectVersion = 77;
	objects = {
		AA01 = {
			isa = PBXProject;
			attributes = {};
			buildConfigurationList = AA10;
			compatibilityVersion = "Xcode 15.0";
			developmentRegion = en;
			hasScannedForEncodings = 0;
			knownRegions = (en, Base);
			mainGroup = AA20;
			projectDirPath = "";
			projectRoot = "";
			targets = (AA02, AA03);
		};
		AA02 = {
			isa = PBXNativeTarget;
			buildConfigurationList = AA10;
			buildPhases = (AA30);
			dependencies = ();
			fileSystemSynchronizedGroups = (AA60);
			name = App;
			productName = App;
			productReference = AA50;
			productType = "com.apple.product-type.application";
		};
		AA03 = {
			isa = PBXNativeTarget;
			buildConfigurationList = AA10;
			buildPhases = (AA31);
			dependencies = ();
			name = Extension;
			productName = Extension;
			productReference = AA51;
			productType = "com.apple.product-type.app-extension";
		};
		AA30 = {
			isa = PBXSourcesBuildPhase;
			buildActionMask = 2147483647;
			files = (AA32);
			runOnlyForDeploymentPostprocessing = 0;
		};
		AA31 = {
			isa = PBXSourcesBuildPhase;
			buildActionMask = 2147483647;
			files = (AA33);
			runOnlyForDeploymentPostprocessing = 0;
		};
		AA32 = {isa = PBXBuildFile; fileRef = AA70 /* Classic.swift */; };
		AA33 = {isa = PBXBuildFile; fileRef = AA71 /* Service.swift */; };
		AA50 = {isa = PBXFileReference; explicitFileType = wrapper.application; path = App.app; sourceTree = BUILT_PRODUCTS_DIR; };
		AA51 = {isa = PBXFileReference; explicitFileType = "wrapper.app-extension"; path = Extension.appex; sourceTree = BUILT_PRODUCTS_DIR; };
		AA60 = {
			isa = PBXFileSystemSynchronizedRootGroup;
			exceptions = (AA61, AA62);
			path = Folder;
			sourceTree = "<group>";
		};
		AA61 = {
			isa = PBXFileSystemSynchronizedBuildFileExceptionSet;
			membershipExceptions = (
				Keep/Info.plist,
				Gone.swift,
			);
			publicHeaders = (
				App.h,
				Keep/Shared.h,
			);
			privateHeaders = (
				Inner.h,
			);
			target = AA02;
		};
		AA62 = {
			isa = PBXFileSystemSynchronizedBuildFileExceptionSet;
			membershipExceptions = (
				Gift.swift,
			);
			target = AA03;
		};
		AA70 = {isa = PBXFileReference; lastKnownFileType = sourcecode.swift; path = Classic.swift; sourceTree = "<group>"; };
		AA71 = {isa = PBXFileReference; lastKnownFileType = sourcecode.swift; path = Service.swift; sourceTree = "<group>"; };
		AA10 = {isa = XCConfigurationList; buildConfigurations = (AA11); defaultConfigurationIsVisible = 0; defaultConfigurationName = Debug; };
		AA11 = {isa = XCBuildConfiguration; buildSettings = {PRODUCT_NAME = App; }; name = Debug; };
		AA20 = {isa = PBXGroup; children = (AA60, AA70, AA71); sourceTree = "<group>"; };
	};
	rootObject = AA01;
}
"#;

    #[test]
    fn a_synchronized_folders_code_links_and_embeds_by_its_exception_set() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // MeloNX's shape: frameworks, an xcframework and a dylib in the
        // app's folder, an exception set putting them in its embed phase.
        let text = SYNCED
            .replace("buildPhases = (AA30);", "buildPhases = (AA30, AA34);")
            .replace(
                "exceptions = (AA61, AA62);",
                "exceptions = (AA61, AA62, AA63);",
            )
            .replace(
                "\t\tAA70 = {",
                r#"		AA34 = {
			isa = PBXCopyFilesBuildPhase;
			dstPath = "";
			dstSubfolderSpec = 10;
			files = ();
			name = "Embed Libraries";
		};
		AA63 = {
			isa = PBXFileSystemSynchronizedGroupBuildPhaseMembershipExceptionSet;
			attributesByRelativePath = {
				"Libs/Kit.xcframework" = (CodeSignOnCopy, RemoveHeadersOnCopy, );
				"Libs/libcore.dylib" = (CodeSignOnCopy, );
			};
			buildPhase = AA34;
			membershipExceptions = (
				Libs/Kit.xcframework,
				Libs/libcore.dylib,
			);
		};
		AA70 = {"#,
            );
        for file in [
            "Folder/Here.swift",
            "Folder/Libs/Kit.xcframework/Info.plist",
            "Folder/Libs/Kit.xcframework/ios-arm64/Kit.framework/Kit",
            "Folder/Libs/Plain.framework/Plain",
            "Folder/Libs/libcore.dylib",
        ] {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "\n").unwrap();
        }
        let project = Project::parse(&text, &root.join("Sync.xcodeproj/project.pbxproj")).unwrap();
        let app = project.target("App").unwrap();
        let settings = app.settings(None, None).unwrap();
        let folder = root.join("Folder/Libs");
        let links = app.links(&settings);
        for link in [
            Link::XcFramework(folder.join("Kit.xcframework")),
            Link::Dylib(folder.join("Plain.framework/Plain")),
            Link::Dylib(folder.join("libcore.dylib")),
        ] {
            assert!(links.contains(&link), "{link:?} in {links:?}");
        }
        let mut copied = app.copied_files(&settings);
        copied.sort();
        assert_eq!(
            copied,
            [
                (
                    folder.join("Kit.xcframework"),
                    "Frameworks".to_owned(),
                    true
                ),
                (folder.join("libcore.dylib"), "Frameworks".to_owned(), false),
            ]
        );
    }

    #[test]
    fn a_synchronized_folder_compiles_as_a_whole_with_exceptions() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("Folder/Keep")).unwrap();
        for file in [
            "Classic.swift",
            "Service.swift",
            "Folder/Here.swift",
            "Folder/Deep.c",
            "Folder/Gone.swift",
            "Folder/Gift.swift",
            "Folder/Keep/Info.plist",
            "Folder/Keep/Note.txt",
        ] {
            std::fs::write(root.join(file), "\n").unwrap();
        }
        let project =
            Project::parse(SYNCED, &root.join("Sync.xcodeproj/project.pbxproj")).expect("parses");
        let names = |target: &str| {
            let target = project.target(target).expect("target");
            let settings = target
                .settings_with(None, None, None, Some(Path::new("/dev")))
                .expect("settings");
            let mut names: Vec<String> = target
                .sources(&settings)
                .into_iter()
                .map(|source| {
                    source
                        .path
                        .strip_prefix(root)
                        .unwrap_or(&source.path)
                        .to_string_lossy()
                        .into_owned()
                })
                .collect();
            names.sort();
            names
        };

        // The app: its phase's own file, the folder's compilable tree, the
        // path its exception set removes, and the non-compilable files, all
        // accounted for. `Gone.swift` stays out; the app compiles `Gift.swift`
        // because the folder is synced into it and only its own removals apply.
        assert_eq!(
            names("App"),
            [
                "Classic.swift",
                "Folder/Deep.c",
                "Folder/Gift.swift",
                "Folder/Here.swift",
            ]
        );
        // The extension: its own file, and the one file the folder's exception
        // set for it puts into its membership — compiled in its own module,
        // so its sources name the class with no import.
        assert_eq!(names("Extension"), ["Folder/Gift.swift", "Service.swift"]);
    }

    /// Signal's app target excludes a folder file the tree does not carry,
    /// with a conditional assignment in the project file:
    /// `"EXCLUDED_SOURCE_FILE_NAMES[arch=*]" = SignalTests/Assets/…`. The
    /// condition names this build, and the pattern, written from the
    /// project's folder, names the file; an assignment for another SDK is
    /// not read, and `INCLUDED_SOURCE_FILE_NAMES` takes a file back.
    #[test]
    fn a_conditional_exclusion_takes_files_out_of_the_phases() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("Folder/Keep")).unwrap();
        for file in [
            "Classic.swift",
            "Service.swift",
            "Folder/Here.swift",
            "Folder/Deep.c",
            "Folder/Gift.swift",
        ] {
            std::fs::write(root.join(file), "\n").unwrap();
        }
        let text = SYNCED.replacen(
            "buildSettings = {PRODUCT_NAME = App; }",
            "buildSettings = {PRODUCT_NAME = App; \"EXCLUDED_SOURCE_FILE_NAMES[arch=*]\" = \"Folder/Here.swift *.c Gift.swift\"; \"EXCLUDED_SOURCE_FILE_NAMES[sdk=macosx*]\" = Classic.swift; INCLUDED_SOURCE_FILE_NAMES = \"Fo?der/G[a-i]ft.swift\"; }",
            1,
        );
        let project = Project::parse(&text, &root.join("Sync.xcodeproj/project.pbxproj")).unwrap();
        let target = project.target("App").unwrap();
        let settings = target
            .settings_with(None, None, None, Some(Path::new("/dev")))
            .unwrap();
        let mut names: Vec<String> = target
            .sources(&settings)
            .into_iter()
            .map(|s| {
                s.path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort();
        assert_eq!(names, ["Classic.swift", "Folder/Gift.swift"]);
    }

    #[test]
    fn source_file_name_patterns_read_as_fnmatch_does() {
        let path = Path::new("/src/SignalTests/Assets/input_video.mp4");
        for pattern in [
            "SignalTests/Assets/input_video.mp4",
            "input_video.mp4",
            "*.mp4",
            "Assets/*",
            "/src/*/Assets/input_?ideo.mp4",
            "[A-Z]*/Assets/*.mp4",
        ] {
            assert!(file_name_matches(pattern, path), "{pattern}");
        }
        for pattern in [
            "Tests/Assets/input_video.mp4",
            "*.mov",
            "Assets",
            "[!S]*/Assets/*.mp4",
        ] {
            assert!(!file_name_matches(pattern, path), "{pattern}");
        }
    }

    #[test]
    fn the_most_specific_condition_that_names_the_build_wins() {
        let mut layer = Dictionary::new();
        for (key, value) in [
            ("OTHER_LDFLAGS", "-plain"),
            ("OTHER_LDFLAGS[sdk=iphoneos*]", "-device"),
            ("OTHER_LDFLAGS[sdk=iphoneos*][arch=arm64]", "-arm64"),
            ("OTHER_LDFLAGS[sdk=iphonesimulator*]", "-simulator"),
            ("ONLY[sdk=macosx*]", "mac"),
        ] {
            layer.insert(key.to_owned(), Value::from(value));
        }
        let resolved = resolve_conditional_keys(&layer, "iphoneos");
        assert_eq!(resolved.str("OTHER_LDFLAGS"), Some("-arm64"));
        assert!(resolved.get("ONLY").is_none());
        assert_eq!(resolved.len(), 1);
    }

    /// A synchronized folder's exception set publishes headers for its
    /// target, in the case the disk spells them: the Headers phase of a
    /// target built from folders alone.
    #[test]
    fn a_synchronized_folder_publishes_its_exception_sets_headers() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("Folder/keep")).unwrap();
        for file in ["Folder/App.h", "Folder/keep/Shared.h", "Folder/Inner.h"] {
            std::fs::write(root.join(file), "\n").unwrap();
        }
        let project =
            Project::parse(SYNCED, &root.join("Sync.xcodeproj/project.pbxproj")).expect("parses");
        let app = project.target("App").expect("target");
        let settings = app
            .settings_with(None, None, None, Some(Path::new("/dev")))
            .expect("settings");
        assert_eq!(
            app.public_headers(&settings),
            [root.join("Folder/App.h"), root.join("Folder/keep/Shared.h")]
        );
        assert_eq!(
            app.private_headers(&settings),
            [root.join("Folder/Inner.h")]
        );
        // Every header under the folder answers a bare include, member of a
        // target or not.
        assert_eq!(
            project.headers(),
            [
                root.join("Folder/App.h"),
                root.join("Folder/Inner.h"),
                root.join("Folder/keep/Shared.h"),
            ]
        );
        // Another target's exception set publishes nothing for it.
        let extension = project.target("Extension").expect("target");
        let settings = extension
            .settings_with(None, None, None, Some(Path::new("/dev")))
            .expect("settings");
        assert!(extension.public_headers(&settings).is_empty());
    }

    #[test]
    fn synchronized_resources_preserve_packages_locales_and_target_membership() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let text = SYNCED
            .replace("path = Folder;", "path = Folder; explicitFolders = (Raw); explicitFileTypes = { shader = sourcecode.metal; };")
            .replace("Keep/Info.plist,", "Keep/Info.plist, Excluded,")
            .replace("Gift.swift,", "Gift.swift, Shared.wav,")
            .replace("PRODUCT_NAME = App;", "PRODUCT_NAME = App; INFOPLIST_FILE = Container/Folder/Config.plist;")
            .replace("children = (AA60, AA70, AA71);", "children = (AA60, AA70, AA71); path = Container;");
        for file in [
            "hero.png",
            "sound.mp3",
            "Shared.wav",
            "Font.otf",
            "Scene.sks",
            "shader",
            "Config.plist",
            "App.entitlements",
            "Prefix.pch",
            "Settings.xcconfig",
            "Source.swift",
            "Header.h",
            "Keep/Info.plist",
            "Excluded/secret.mp3",
            ".hidden/file.png",
            ".DS_Store",
            "fr.lproj/Localizable.strings",
            "Base.lproj/Main.storyboard",
            "Images.xcassets/hero.imageset/Contents.json",
            "Images.xcassets/hero.imageset/hero.png",
            "AppIcon.icon/icon.json",
            "AppIcon.icon/Assets/logo.svg",
            "Extra.bundle/Inner/data.json",
            "Extra.bundle/DoNotCompile.swift",
            "Ships.atlas/ship.png",
            "Raw/Inner/file.wav",
        ] {
            let path = root.join("Container/Folder").join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, file).unwrap();
        }
        let project = Project::parse(&text, &root.join("Sync.xcodeproj/project.pbxproj")).unwrap();
        let app = project.target("App").unwrap();
        let settings = app.settings(None, None).unwrap();
        let mut resources: Vec<_> = app
            .resources(&settings)
            .into_iter()
            .map(|r| {
                (
                    r.path
                        .strip_prefix(root.join("Container/Folder"))
                        .unwrap()
                        .to_string_lossy()
                        .into_owned(),
                    r.locale,
                )
            })
            .collect();
        resources.sort();
        assert_eq!(
            resources,
            vec![
                ("AppIcon.icon".into(), None),
                ("Base.lproj/Main.storyboard".into(), Some("Base".into())),
                ("Extra.bundle".into(), None),
                ("Font.otf".into(), None),
                ("Images.xcassets".into(), None),
                ("Raw".into(), None),
                ("Scene.sks".into(), None),
                ("Shared.wav".into(), None),
                ("Ships.atlas".into(), None),
                ("fr.lproj/Localizable.strings".into(), Some("fr".into())),
                ("hero.png".into(), None),
                ("sound.mp3".into(), None),
            ]
        );
        // An Icon Composer icon is actool's input whole, not its layers.
        assert!(app
            .resources(&settings)
            .iter()
            .any(|r| r.path.ends_with("AppIcon.icon") && r.kind == FileType::IconComposer));
        let sources = app.sources(&settings);
        assert!(sources
            .iter()
            .any(|s| s.path.ends_with("shader") && s.kind == FileType::Metal));
        assert!(!sources
            .iter()
            .any(|s| s.path.ends_with("DoNotCompile.swift")));
        let extension = project.target("Extension").unwrap();
        let settings = extension.settings(None, None).unwrap();
        let resources = extension.resources(&settings);
        assert_eq!(resources.len(), 1);
        assert!(resources[0].path.ends_with("Shared.wav"));
    }

    #[test]
    fn inherited_pulls_the_layer_below() {
        let project = dict_of(|d| {
            d.insert(
                "HEADER_SEARCH_PATHS".to_owned(),
                Value::from(vec![Value::from("/sdk/include")]),
            );
        });
        let target = dict_of(|d| {
            d.insert(
                "HEADER_SEARCH_PATHS".to_owned(),
                Value::from(vec![Value::from("$(inherited)"), Value::from("/mine")]),
            );
            d.insert("ONLY_TARGET".to_owned(), Value::from("YES"));
        });
        let merged = merge_layers([&project, &target]);
        assert_eq!(
            words(merged.get("HEADER_SEARCH_PATHS").unwrap()),
            ["/sdk/include", "/mine"]
        );
        assert_eq!(merged.str("ONLY_TARGET"), Some("YES"));
    }

    #[test]
    fn a_setting_referring_to_itself_takes_the_layer_below() {
        // One app enters its identifiers this way: the app's own config repeats the
        // name to inherit the project's, and an extension writes its suffix
        // beside the reference - `com.example.Shell`, and `com.example.Shell.FileProvider`.
        let project = dict_of(|d| {
            d.insert(
                "PRODUCT_BUNDLE_IDENTIFIER".to_owned(),
                Value::from("$(ROOT_BUNDLE_IDENTIFIER)"),
            );
            d.insert(
                "ROOT_BUNDLE_IDENTIFIER".to_owned(),
                Value::from("com.example.Shell"),
            );
        });
        let app = dict_of(|d| {
            d.insert(
                "PRODUCT_BUNDLE_IDENTIFIER".to_owned(),
                Value::from("$(PRODUCT_BUNDLE_IDENTIFIER)"),
            );
        });
        let provider = dict_of(|d| {
            d.insert(
                "PRODUCT_BUNDLE_IDENTIFIER".to_owned(),
                Value::from("$(PRODUCT_BUNDLE_IDENTIFIER).FileProvider"),
            );
        });
        assert_eq!(
            settings(merge_layers([&project, &app])).bundle_id(),
            Some("com.example.Shell".to_owned()),
            "a layer that repeats its own name inherits the layer below"
        );
        assert_eq!(
            settings(merge_layers([&project, &provider])).bundle_id(),
            Some("com.example.Shell.FileProvider".to_owned()),
            "the suffix written beside the reference survives"
        );
    }

    fn settings(map: Dictionary) -> Settings {
        Settings {
            map,
            developer_dir: None,
            vars: BTreeMap::from([
                ("SRCROOT".to_owned(), "/proj/ios".to_owned()),
                ("SDKROOT".to_owned(), "/sdk/iPhoneOS.sdk".to_owned()),
            ]),
            src_root: PathBuf::from("/proj/ios"),
            sdk_root: Some(PathBuf::from("/sdk/iPhoneOS.sdk")),
            built_products: None,
            configuration: "Debug".to_owned(),
        }
    }

    #[test]
    fn upcoming_features_are_named_the_way_the_compiler_names_them() {
        let map = dict_of(|d| {
            d.insert(
                "SWIFT_UPCOMING_FEATURE_INTERNAL_IMPORTS_BY_DEFAULT".to_owned(),
                Value::from("YES"),
            );
            d.insert(
                "SWIFT_UPCOMING_FEATURE_ISOLATED_DEFAULT_VALUES".to_owned(),
                Value::from("NO"),
            );
            d.insert(
                "SWIFT_UPCOMING_FEATURE_IMPORT_OBJC_FORWARD_DECLS".to_owned(),
                Value::from("YES"),
            );
        });
        // Checked keys reach the compiler in its own spelling, in table
        // order; `NO` stays out.
        assert_eq!(
            settings(map).upcoming_features(),
            ["ImportObjcForwardDeclarations", "InternalImportsByDefault"]
        );
    }

    #[test]
    fn sdk_setting_reads_the_setting_not_the_sdk_directory() {
        // `$(SDKROOT)` expands to the SDK directory while the SDKROOT setting
        // names the SDK. Reading the built-in skipped every target that leaves
        // SDKROOT to the default.
        assert_eq!(settings(Dictionary::new()).sdk_setting(), "iphoneos");
        let mut map = Dictionary::new();
        map.insert("SDKROOT".to_owned(), Value::from("macosx"));
        assert_eq!(settings(map).sdk_setting(), "macosx");
    }

    #[test]
    fn variables_expand_recursively() {
        let map = dict_of(|d| {
            d.insert(
                "HEADER_SEARCH_PATHS".to_owned(),
                Value::from(vec![
                    Value::from("$(inherited)"),
                    Value::from("$(SRCROOT)/../src"),
                    Value::from("$(SDKROOT)/System/Library/Frameworks"),
                    Value::from("$(MINE)"),
                ]),
            );
            d.insert("MINE".to_owned(), Value::from("$(SRCROOT)/Native"));
        });
        let settings = settings(map);
        assert_eq!(
            settings.list("HEADER_SEARCH_PATHS"),
            [
                "/proj/ios/../src",
                "/sdk/iPhoneOS.sdk/System/Library/Frameworks",
                "/proj/ios/Native",
            ],
            "an empty inherited layer contributes no word"
        );
        assert_eq!(
            settings.path_setting("INFOPLIST_FILE"),
            None,
            "absent settings resolve to nothing"
        );
    }

    #[test]
    fn a_name_built_from_a_setting_names_a_setting() {
        // One app chooses its log handler per platform with
        // `APP_LOGGER = $(APP_LOGGER_$(PLATFORM_NAME))`. The name of the
        // setting exists only once the inner reference has been read, so an
        // expansion that looks the raw name up finds nothing and leaves the
        // setting empty - which is how the kernel was built with no log
        // handler at all, and its `log_line` compiled out of the archive.
        let map = dict_of(|d| {
            d.insert("PLATFORM".to_owned(), Value::from("iphoneos"));
            d.insert(
                "APP_LOGGER".to_owned(),
                Value::from("$(APP_LOGGER_$(PLATFORM))"),
            );
            d.insert("APP_LOGGER_iphoneos".to_owned(), Value::from("nslog"));
        });
        assert_eq!(
            settings(map).get("APP_LOGGER"),
            Some("nslog".to_owned()),
            "the name is expanded before it is looked up"
        );
    }

    #[test]
    fn recursive_variables_terminate() {
        let map = dict_of(|d| {
            d.insert("A".to_owned(), Value::from("$(B)"));
            d.insert("B".to_owned(), Value::from("$(A)"));
        });
        let settings = settings(map);
        // The cap stops the recursion; the exact bytes left do not matter.
        let _ = settings.get("A");
    }

    #[test]
    fn paths_are_normalised_lexically() {
        assert_eq!(
            normalize(Path::new("/a/ios/../src/x.c")),
            PathBuf::from("/a/src/x.c")
        );
        // A `..` that climbs past the root stays: the filesystem decides.
        assert_eq!(normalize(Path::new("/a/../../b")), PathBuf::from("/../b"));
        assert_eq!(normalize(Path::new("./a/./b")), PathBuf::from("a/b"));
        assert_eq!(normalize(Path::new(".")), PathBuf::from("."));
        assert_eq!(normalize(Path::new("./")), PathBuf::from("."));
    }

    #[test]
    fn file_types_come_from_declaration_then_extension() {
        assert_eq!(
            FileType::from_pbx(Some("sourcecode.swift"), "Any"),
            FileType::Swift
        );
        assert_eq!(
            FileType::from_pbx(None, "libsodium.a"),
            FileType::StaticLibrary
        );
        assert_eq!(
            FileType::from_pbx(None, "NetDisplay.app"),
            FileType::Product
        );
        assert_eq!(
            FileType::from_pbx(Some("archive.ar"), "libsodium.dylib"),
            FileType::StaticLibrary,
            "the declared type wins"
        );
    }

    #[test]
    fn xcconfigs_include_and_assign() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("base.xcconfig"),
            "// comment\nBASE = 1\nSHARED = base\n#include \"child.xcconfig\"\n#include? \"Missing.xcconfig\"\nLAST = $(BASE)\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("child.xcconfig"),
            "SHARED = child\nSKIPPED[sdk=iphoneos*] = yes\nSIM_ONLY[sdk=iphonesimulator*][arch=arm64] = yes\nMULTI = one \\\n two\n#include? \"present.xcconfig\"\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("present.xcconfig"), "MULTI = present\n").unwrap();
        let mut out = Dictionary::new();
        parse_xcconfig(
            &dir.path().join("base.xcconfig"),
            &mut out,
            &mut Vec::new(),
            "iphoneos",
        )
        .unwrap();
        assert_eq!(out.str("BASE"), Some("1"));
        assert_eq!(out.str("SHARED"), Some("child"), "the include wins");
        assert_eq!(out.str("LAST"), Some("$(BASE)"));
        // A `?` include of a file that exists is read like any other, and one
        // of a file that does not is skipped: one app includes its private
        // `User.xcconfig` this way.
        assert_eq!(out.str("MULTI"), Some("present"));
        // An assignment conditional on the SDK this build reads is applied;
        // MediaRTC chooses its Rust target this way. A condition naming
        // an SDK the build is not — the simulator's — skips its assignment.
        assert_eq!(out.str("SKIPPED"), Some("yes"));
        assert!(!out.contains_key("SIM_ONLY"), "not the simulator's");
    }

    #[test]
    fn headers_are_the_files_a_source_names_bare() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.h"), "#define X 1\n").unwrap();
        std::fs::write(dir.path().join("main.c"), "#include \"config.h\"\n").unwrap();
        let text = SUBPROJECT.replace(
            "\t\tAA20 = {isa = PBXGroup; children = (); sourceTree = \"<group>\"; };",
            "\t\tAA20 = {isa = PBXGroup; children = (); sourceTree = \"<group>\"; };\n\
             \t\tAA21 = {isa = PBXFileReference; lastKnownFileType = sourcecode.c.h; path = config.h; sourceTree = \"<group>\"; };\n\
             \t\tAA22 = {isa = PBXFileReference; lastKnownFileType = sourcecode.c.c; path = main.c; sourceTree = \"<group>\"; };",
        );
        let project =
            Project::parse(&text, &dir.path().join("Project.xcodeproj/project.pbxproj")).unwrap();

        // The header is there for a source to name; the source is not a header,
        // and a reference to a file that is not on disk names nothing.
        assert_eq!(project.headers(), vec![dir.path().join("config.h")]);
    }
    #[test]
    fn a_localized_resource_finds_its_directory() {
        // One app's wall: the Localizable.strings variant group stands in
        // "Supporting Files" - its `path` names the directory, its children
        // carry only the locale's part - while the stringsdict group's
        // children carry the full path from the root, its `path` naming the
        // resource. The build reads each child where the disk stands it.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("iOSClient/Supporting Files/en.lproj")).unwrap();
        std::fs::write(
            root.join("iOSClient/Supporting Files/en.lproj/Localizable.strings"),
            "key = value;\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.join("Supporting Files/de.lproj")).unwrap();
        std::fs::write(
            root.join("Supporting Files/de.lproj/Localizable.stringsdict"),
            "<plist/>\n",
        )
        .unwrap();
        let text = r#"// !$*UTF8*$!
{
	archiveVersion = 1;
	classes = {};
	objectVersion = 56;
	objects = {
		AA01 = {
			isa = PBXProject;
			attributes = {};
			buildConfigurationList = AA10;
			compatibilityVersion = "Xcode 14.0";
			developmentRegion = en;
			hasScannedForEncodings = 0;
			knownRegions = (en, Base);
			mainGroup = AA20;
			projectDirPath = "";
			projectRoot = "";
			targets = (AA02);
		};
		AA02 = {
			isa = PBXNativeTarget;
			buildConfigurationList = AA10;
			buildPhases = (AA30);
			dependencies = ();
			name = App;
			productName = App;
			productReference = AA50;
			productType = "com.apple.product-type.application";
		};
		AA30 = {
			isa = PBXResourcesBuildPhase;
			buildActionMask = 2147483647;
			files = (AA32, AA33);
			runOnlyForDeploymentPostprocessing = 0;
		};
		AA32 = {isa = PBXBuildFile; fileRef = AA60 /* Localizable.strings */; };
		AA33 = {isa = PBXBuildFile; fileRef = AA70 /* Localizable.stringsdict */; };
		AA50 = {isa = PBXFileReference; explicitFileType = wrapper.application; path = App.app; sourceTree = BUILT_PRODUCTS_DIR; };
		AA60 = {
			isa = PBXVariantGroup;
			children = (AA61);
			name = Localizable.strings;
			path = "Supporting Files";
			sourceTree = "<group>";
		};
		AA61 = {isa = PBXFileReference; lastKnownFileType = text.plist.strings; name = en; path = en.lproj/Localizable.strings; sourceTree = "<group>"; };
		AA70 = {
			isa = PBXVariantGroup;
			children = (AA71);
			path = Localizable.stringsdict;
			sourceTree = "<group>";
		};
		AA71 = {isa = PBXFileReference; lastKnownFileType = text.plist.stringsdict; name = de; path = "Supporting Files/de.lproj/Localizable.stringsdict"; sourceTree = "<group>"; };
		AA10 = {isa = XCConfigurationList; buildConfigurations = (AA11); defaultConfigurationIsVisible = 0; defaultConfigurationName = Release; };
		AA11 = {isa = XCBuildConfiguration; buildSettings = {PRODUCT_NAME = App; }; name = Release; };
		AA20 = {
			isa = PBXGroup;
			children = (AA80 /* iOSClient */, AA90 /* Localizations */);
			sourceTree = "<group>";
		};
		AA80 = {isa = PBXGroup; children = (AA60 /* Localizable.strings */); path = iOSClient; sourceTree = "<group>"; };
		AA90 = {isa = PBXGroup; children = (AA70 /* Localizable.stringsdict */); name = Localizations; sourceTree = "<group>"; };
	};
	rootObject = AA01;
}
"#;
        let project = Project::parse(text, &root.join("App.xcodeproj/project.pbxproj")).unwrap();
        let target = project.target("App").expect("App");
        let resources: Vec<(PathBuf, Option<String>)> = target
            .resources(&settings(Dictionary::new()))
            .into_iter()
            .map(|resource| (resource.path, resource.locale))
            .collect();
        assert_eq!(
            resources,
            [
                (
                    root.join("iOSClient/Supporting Files/en.lproj/Localizable.strings"),
                    Some("en".to_owned()),
                ),
                (
                    root.join("Supporting Files/de.lproj/Localizable.stringsdict"),
                    Some("de".to_owned()),
                ),
            ],
            "each locale's file rides its group's place on disk"
        );
    }

    /// One `.xcodeproj` on disk: `name` builds an app (true) or a framework,
    /// and carries a shared scheme of its own.
    fn write_project(dir: &Path, name: &str, app: bool) -> PathBuf {
        let project = dir.join(format!("{name}.xcodeproj"));
        std::fs::create_dir_all(project.join("xcshareddata/xcschemes")).expect("dirs");
        let product_type = if app {
            APP_PRODUCT_TYPE
        } else {
            "com.apple.product-type.framework"
        };
        std::fs::write(
            project.join("project.pbxproj"),
            format!(
                r#"// !$*UTF8*$!
{{
	archiveVersion = 1;
	classes = {{}};
	objectVersion = 50;
	objects = {{
		AA01 = {{isa = PBXProject; attributes = {{}}; buildConfigurationList = AA10; compatibilityVersion = "Xcode 9.0"; developmentRegion = en; hasScannedForEncodings = 0; knownRegions = (en); mainGroup = AA20; projectDirPath = ""; projectRoot = ""; targets = (AA02); }};
		AA02 = {{isa = PBXNativeTarget; buildPhases = (); dependencies = (); name = "{name}"; productName = "{name}"; productType = "{product_type}"; }};
		AA10 = {{isa = XCConfigurationList; buildConfigurations = (AA11); defaultConfigurationName = Release; }};
		AA11 = {{isa = XCBuildConfiguration; buildSettings = {{}}; name = Release; }};
		AA20 = {{isa = PBXGroup; children = (); sourceTree = "<group>"; }};
	}};
	rootObject = AA01;
}}
"#
            ),
        )
        .expect("pbxproj");
        std::fs::write(
            project.join(format!("xcshareddata/xcschemes/{name}.xcscheme")),
            "<Scheme/>",
        )
        .expect("scheme");
        project
    }

    #[test]
    fn a_workspace_builds_the_project_its_scheme_names() {
        let dir = tempfile::tempdir().expect("tmp");
        let root = dir.path();
        let app = write_project(root, "App", true);
        // CocoaPods puts its project one directory down, and a hard include
        // of one that is missing — a checkout before `pod install` — leaves
        // the app's project as the workspace's only member on disk.
        std::fs::create_dir_all(root.join("Pods")).expect("pods");
        let pods = write_project(&root.join("Pods"), "Pods", false);
        let workspace = root.join("App.xcworkspace");
        std::fs::create_dir_all(&workspace).expect("workspace");
        std::fs::write(
            workspace.join("contents.xcworkspacedata"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Workspace version = "1.0">
   <FileRef location = "group:App.xcodeproj"></FileRef>
   <FileRef location = "group:Pods/Pods.xcodeproj"></FileRef>
</Workspace>
"#,
        )
        .expect("contents");
        assert_eq!(workspace_members(&workspace), [app.clone(), pods.clone()]);
        // Xcode builds the member its scheme lives in.
        assert_eq!(
            project_in_workspace(&workspace, Some("App"), None).expect("app"),
            app
        );
        assert_eq!(
            project_in_workspace(&workspace, Some("Pods"), None).expect("pods"),
            pods
        );
        // A target's name answers the same question.
        assert_eq!(
            project_in_workspace(&workspace, None, Some("App")).expect("app"),
            app
        );
        // With neither, the member that carries the app.
        assert_eq!(
            project_in_workspace(&workspace, None, None).expect("app"),
            app
        );
        // A scheme no member defines builds nothing.
        assert!(project_in_workspace(&workspace, Some("Other"), None).is_err());
    }
}
