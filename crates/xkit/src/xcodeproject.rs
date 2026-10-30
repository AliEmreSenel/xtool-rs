//! Xcode project generation for editors.
//!
//! `xtool dev generate-xcode-project` writes the project a sourcekit-lsp
//! needs to read an iOS package: the package is referenced as a local SwiftPM
//! package, every Swift file sits in a target, and each product — the app
//! first, then every extension — gets a target carrying its bundle ID,
//! deployment target and Info.plist. The tree mirrors Xtool's upstream
//! XcodePacker:
//!
//! ```text
//! xtool/<App>.xcworkspace/contents.xcworkspacedata   package + project
//! xtool/.xtool-tmp/<product>/empty.c                 the one compiled source
//! xtool/.xtool-tmp/<product>/Info.plist              generated, project plist merged in
//! xtool/.xtool-tmp/<App>.xcodeproj/project.pbxproj   one target per product
//! ```
//!
//! The project is not a build recipe; `xtool dev build` still drives SwiftPM.
//!
//! Object IDs reproduce XcodeProj's `ReferenceGenerator`: an uppercase MD5 of
//! `{acronym}_{TypeName}-{ids joined by '-'}_{counter}`, cut to 24 hex
//! characters; IDs the schema provides (`xtool:<target>`) are kept verbatim.
//! The text keeps XcodeProj's `CommentedString` quoting rules, so the same
//! plan writes the same bytes. Info.plist keys come out sorted — Xcode's own
//! key order is a serialization accident.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use md5::{Digest, Md5};
use plist::{Dictionary, Value};

use crate::{pack, Error, Result};

/// The target's only compiled source: the app's code comes from the package.
const EMPTY_C: &str = "// leave this file empty\n";

/// The package, seen from `.xtool-tmp/<App>.xcodeproj`.
const LSPR_PATH: &str = "../..";

const RESOURCES_PHASE: &str = "Copy Root Resources";
const EMBED_PHASE: &str = "Embed App Extensions";

/// The object sections a pbxproj can carry, in the order the encoder walks
/// them, alphabetical.
const SECTIONS: &[&str] = &[
    "PBXBuildFile",
    "PBXBuildRule",
    "PBXContainerItemProxy",
    "PBXCopyFilesBuildPhase",
    "PBXFileReference",
    "PBXFrameworksBuildPhase",
    "PBXGroup",
    "PBXHeadersBuildPhase",
    "PBXNativeTarget",
    "PBXProject",
    "PBXResourcesBuildPhase",
    "PBXShellScriptBuildPhase",
    "PBXSourcesBuildPhase",
    "PBXTargetDependency",
    "PBXVariantGroup",
    "XCBuildConfiguration",
    "XCConfigurationList",
    "XCLocalSwiftPackageReference",
    "XCRemoteSwiftPackageReference",
    "XCSwiftPackageProductDependency",
    "XCVersionGroup",
];

/// One product as the generated project sees it.
#[derive(Debug)]
pub struct XcodeTarget {
    /// SwiftPM product name, `Foo`.
    pub product: String,
    /// Xcode target name: `Foo-App`, `Foo-Extension`.
    pub target_name: String,
    /// Schema object ID, kept verbatim: `xtool:Foo-App`.
    pub object_id: String,
    pub bundle_id: String,
    pub deployment_target: String,
    pub is_app: bool,
    /// Entitlements from `xtool.yml`, as given.
    pub entitlements: Option<String>,
    /// `UIDeviceFamily`, moved from the Info.plist to `TARGETED_DEVICE_FAMILY`.
    pub device_family: Option<String>,
    /// The Info.plist to write, after defaults and the project's own plist.
    pub info_plist: Dictionary,
}

/// The whole plan: the app target first, extensions after it.
#[derive(Debug)]
pub struct XcodePlan {
    /// Name of the generated project: the app's product.
    pub name: String,
    pub targets: Vec<XcodeTarget>,
    /// The package's Swift sources, relative to the package root.
    pub sources: Vec<PathBuf>,
    /// Root resources, the icon included, relative to the package root.
    pub resources: Vec<PathBuf>,
}

/// Resolve `xtool.yml` and the package into a plan. `min_os` is the manifest's
/// deployment target.
pub fn plan_products(
    root: &Path,
    schema: &pack::PackSchema,
    product: &str,
    min_os: &str,
) -> Result<XcodePlan> {
    let app_bundle = schema.bundle_id_for(product);
    let mut targets = vec![XcodeTarget::new(
        product,
        true,
        app_bundle.clone(),
        min_os,
        schema.entitlements_path.clone(),
        schema.icon_path.as_deref(),
    )];
    merge_info(&mut targets[0], schema.info_path.as_deref())?;
    for extension in schema.extensions.clone().unwrap_or_default() {
        // An extension's ID sits under the app's, which is what the signing
        // profile's wildcard is matched against.
        let bundle = extension
            .bundle_id
            .clone()
            .unwrap_or_else(|| format!("{app_bundle}.{}", extension.product));
        let mut target = XcodeTarget::new(
            &extension.product,
            false,
            bundle,
            min_os,
            extension.entitlements_path.clone(),
            None,
        );
        merge_info(&mut target, Some(&extension.info_path))?;
        targets.push(target);
    }
    for target in &mut targets {
        target.take_device_family();
    }

    let mut resources: Vec<PathBuf> = schema
        .resources
        .clone()
        .unwrap_or_default()
        .into_iter()
        .map(PathBuf::from)
        .collect();
    if let Some(icon) = &schema.icon_path {
        let icon = PathBuf::from(icon);
        if !resources.contains(&icon) {
            resources.push(icon);
        }
    }

    Ok(XcodePlan {
        name: product.to_owned(),
        targets,
        sources: swift_sources(root),
        resources,
    })
}

impl XcodeTarget {
    fn new(
        product: &str,
        is_app: bool,
        bundle_id: String,
        deployment_target: &str,
        entitlements: Option<String>,
        icon: Option<&str>,
    ) -> Self {
        let suffix = if is_app { "App" } else { "Extension" };
        let target_name = format!("{product}-{suffix}");
        Self {
            product: product.to_owned(),
            object_id: format!("xtool:{target_name}"),
            target_name,
            bundle_id: bundle_id.clone(),
            deployment_target: deployment_target.to_owned(),
            is_app,
            entitlements,
            device_family: None,
            info_plist: default_info(is_app, product, &bundle_id, deployment_target, icon),
        }
    }

    /// `UIDeviceFamily` is a build setting, not a runtime key: Xcode moves it
    /// to `TARGETED_DEVICE_FAMILY` and drops it from the plist.
    fn take_device_family(&mut self) {
        let Some(family) = self.info_plist.remove("UIDeviceFamily") else {
            return;
        };
        let parts = family
            .as_array()
            .into_iter()
            .flatten()
            .map(|v| {
                v.as_signed_integer()
                    .map(|n| n.to_string())
                    .or_else(|| v.as_string().map(str::to_owned))
                    .unwrap_or_default()
            })
            .collect::<Vec<_>>()
            .join(",");
        self.device_family = Some(parts);
    }
}

/// The Info.plist every target starts from.
fn default_info(
    is_app: bool,
    product: &str,
    bundle_id: &str,
    deployment_target: &str,
    icon: Option<&str>,
) -> Dictionary {
    let mut d = Dictionary::new();
    d.insert("CFBundleDevelopmentRegion".into(), Value::from("en"));
    d.insert("CFBundleDisplayName".into(), Value::from(product));
    d.insert("CFBundleExecutable".into(), Value::from(product));
    d.insert("CFBundleIdentifier".into(), Value::from(bundle_id));
    d.insert("CFBundleInfoDictionaryVersion".into(), Value::from("6.0"));
    d.insert("CFBundleName".into(), Value::from(product));
    d.insert(
        "CFBundlePackageType".into(),
        Value::from(if is_app { "APPL" } else { "XPC!" }),
    );
    d.insert("CFBundleShortVersionString".into(), Value::from("1.0.0"));
    d.insert("CFBundleVersion".into(), Value::from("1"));
    d.insert("MinimumOSVersion".into(), Value::from(deployment_target));
    if is_app {
        d.insert(
            "UIDeviceFamily".into(),
            Value::from(vec![Value::from(1i64), Value::from(2i64)]),
        );
        d.insert(
            "UISupportedInterfaceOrientations".into(),
            Value::from(vec![
                Value::from("UIInterfaceOrientationPortrait"),
                Value::from("UIInterfaceOrientationLandscapeLeft"),
                Value::from("UIInterfaceOrientationLandscapeRight"),
            ]),
        );
        d.insert(
            "UILaunchScreen".into(),
            Value::Dictionary(Dictionary::new()),
        );
        if let Some(icon) = icon {
            // The plist names the icon file; the bundle carries it without the
            // extension.
            let stem = Path::new(icon)
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| icon.to_owned());
            d.insert("CFBundleIconFile".into(), Value::from(stem));
        }
    } else {
        d.insert("NSExtension".into(), Value::Dictionary(Dictionary::new()));
    }
    d
}

/// The project's own Info.plist wins over the generated defaults.
fn merge_info(target: &mut XcodeTarget, path: Option<&str>) -> Result<()> {
    let Some(path) = path else {
        return Ok(());
    };
    let value = plist::Value::from_file(path)
        .map_err(|e| Error::msg(format!("cannot read Info.plist {path}: {e}")))?;
    let user = value
        .as_dictionary()
        .ok_or_else(|| Error::msg(format!("{path} is not a plist dictionary")))?
        .clone();
    for (key, value) in user {
        target.info_plist.insert(key, value);
    }
    Ok(())
}

/// Every Swift file under `Sources/`, the SwiftPM convention.
fn swift_sources(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    collect_swift(&root.join("Sources"), root, &mut out);
    out.sort();
    out
}

fn collect_swift(dir: &Path, root: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_swift(&path, root, out);
        } else if path.extension().is_some_and(|e| e == "swift") {
            if let Ok(rel) = path.strip_prefix(root) {
                out.push(rel.to_owned());
            }
        }
    }
}

/// Write the tree: the per-product directories, the project, and the
/// workspace that opens it beside the package. Returns the workspace path.
pub fn generate(root: &Path, plan: &XcodePlan) -> Result<PathBuf> {
    let tmp = root.join(pack::BUILDER_DIR);
    if tmp.exists() {
        std::fs::remove_dir_all(&tmp)?;
    }
    std::fs::create_dir_all(&tmp)?;

    for target in &plan.targets {
        let dir = tmp.join(&target.product);
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join("empty.c"), EMPTY_C)?;
        plist::Value::Dictionary(target.info_plist.clone()).to_file_xml(dir.join("Info.plist"))?;
    }

    let project = tmp.join(format!("{}.xcodeproj", plan.name));
    std::fs::create_dir_all(&project)?;
    std::fs::write(project.join("project.pbxproj"), pbxproj(plan, root))?;
    let inner = project.join("project.xcworkspace");
    std::fs::create_dir_all(&inner)?;
    std::fs::write(
        inner.join("contents.xcworkspacedata"),
        workspace_xml(&["self:"]),
    )?;

    let workspace = root
        .join("xtool")
        .join(format!("{}.xcworkspace", plan.name));
    std::fs::create_dir_all(&workspace)?;
    std::fs::write(
        workspace.join("contents.xcworkspacedata"),
        workspace_xml(&[
            "container:..",
            &format!("group:.xtool-tmp/{}.xcodeproj", plan.name),
        ]),
    )?;
    Ok(std::fs::canonicalize(workspace)?)
}

/// A workspace file: three-space indents, `key = "value"`, as AEXML writes.
fn workspace_xml(locations: &[&str]) -> String {
    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<Workspace\n   version = \"1.0\">\n",
    );
    for location in locations {
        out.push_str(&format!(
            "   <FileRef\n      location = \"{location}\">\n   </FileRef>\n"
        ));
    }
    out.push_str("</Workspace>\n");
    out
}

// --- the pbxproj -------------------------------------------------------------

/// A pbxproj value.
#[derive(Clone)]
enum Val {
    Text(String),
    /// A string the encoder always quotes, whatever bytes it holds.
    Quoted(String),
    Number(i64),
    Ref {
        id: String,
        comment: Option<String>,
    },
    List(Vec<Val>),
    Dict(Vec<(String, Val)>),
}

/// One object: an id, a key comment, and its serialized dictionary.
struct Object {
    id: String,
    isa: &'static str,
    comment: Option<String>,
    /// Build files and file references are written on one line, as Xcode does.
    inline: bool,
    entries: Vec<(String, Val)>,
}

fn text(value: impl Into<String>) -> Val {
    Val::Text(value.into())
}

fn quoted(value: impl Into<String>) -> Val {
    Val::Quoted(value.into())
}

fn reference(id: &str, comment: Option<&str>) -> Val {
    Val::Ref {
        id: id.to_owned(),
        comment: comment.map(str::to_owned),
    }
}

fn basename(path: &str) -> &str {
    Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(path)
}

/// A resource path, seen from `.xtool-tmp/<App>.xcodeproj`: three levels up
/// and into the package.
fn prefixed(rel: &Path) -> String {
    format!("../../../{}", rel.to_string_lossy())
}

/// The directory of a source file, seen from the project.
fn source_dir(rel: &Path) -> String {
    match rel.parent().filter(|p| !p.as_os_str().is_empty()) {
        Some(dir) => prefixed(dir),
        None => LSPR_PATH.to_owned(),
    }
}

/// The pbxproj text. The layout is XcodeProj's `PBXProjEncoder`: sections in
/// alphabetical order, objects within a section sorted by id, `isa` first,
/// the rest of the keys alphabetical.
fn pbxproj(plan: &XcodePlan, root: &Path) -> String {
    let name = plan.name.as_str();
    let app = plan
        .targets
        .first()
        .expect("plan_products always puts the app first");
    let mut gen = Generator::default();
    let mut objects: Vec<Object> = Vec::new();

    let project = gen.generate("PBXProject", &[name]);
    let lspr = gen.generate("XCLocalSwiftPackageReference", &[name, LSPR_PATH]);
    let sppd: Vec<String> = plan
        .targets
        .iter()
        .map(|t| {
            gen.generate(
                "XCSwiftPackageProductDependency",
                &[name, &t.target_name, &t.product],
            )
        })
        .collect();
    // Targets keep the schema's IDs, so `xtool.yml` objects and Xcode targets
    // name the same thing.

    // Groups: one directory per product, then Products.
    let root_group = gen.generate("PBXGroup", &[name]);
    struct Group {
        id: String,
        empty: String,
        info: String,
        children: Vec<Val>,
        /// Source file references: (FR id, file name).
        sources: Vec<(String, String)>,
        /// Resource file references: (FR id, prefixed path).
        resources: Vec<(String, String)>,
    }
    let mut groups: Vec<Group> = Vec::new();
    for target in &plan.targets {
        let id = gen.generate("PBXGroup", &[name, &target.product]);
        let empty = gen.generate("PBXFileReference", &[name, &target.product, "empty.c"]);
        let info = gen.generate("PBXFileReference", &[name, &target.product, "Info.plist"]);
        let sources: Vec<(String, String)> = plan
            .sources
            .iter()
            .map(|s| {
                let file = s
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned();
                let fr = gen.generate("PBXFileReference", &[name, &target.product, &file]);
                (fr, file)
            })
            .collect();
        let resources: Vec<(String, String)> = plan
            .resources
            .iter()
            .map(|r| {
                let path = prefixed(r);
                (
                    gen.generate("PBXFileReference", &[name, &target.product, &path]),
                    path,
                )
            })
            .collect();
        let mut children = vec![
            reference(&empty, Some("empty.c")),
            reference(&info, Some("Info.plist")),
        ];
        children.extend(sources.iter().map(|(fr, file)| reference(fr, Some(file))));
        children.extend(resources.iter().map(|(fr, path)| reference(fr, Some(path))));
        groups.push(Group {
            id,
            empty,
            info,
            children,
            sources,
            resources,
        });
    }

    let products_group = gen.generate("PBXGroup", &[name, "Products"]);
    let product_frs: Vec<(String, String)> = plan
        .targets
        .iter()
        .map(|t| {
            let file = format!(
                "{}.{}",
                t.target_name,
                if t.is_app { "app" } else { "appex" }
            );
            (
                gen.generate("PBXFileReference", &[name, "Products", &file]),
                file,
            )
        })
        .collect();

    // Sources and Frameworks are shared: built for the app, extensions reuse
    // them, so one pair of phases carries the whole project.
    let sources_phase = gen.generate("PBXSourcesBuildPhase", &[name, &app.target_name, "Sources"]);
    // Every group lists every source, so the shared phase is built from the
    // app's group: one build file per file, which the extensions reuse.
    let source_bfs: Vec<(String, String, String)> = groups[0]
        .sources
        .iter()
        .map(|(fr, file)| {
            (
                gen.generate("PBXBuildFile", &[name, &app.target_name, "Sources", fr]),
                fr.clone(),
                file.clone(),
            )
        })
        .collect();
    let frameworks_phase = gen.generate(
        "PBXFrameworksBuildPhase",
        &[name, &app.target_name, "Frameworks"],
    );
    let framework_bfs: Vec<(String, usize)> = plan
        .targets
        .iter()
        .enumerate()
        .map(|(i, _)| {
            (
                gen.generate("PBXBuildFile", &[name, &app.target_name, "Frameworks"]),
                i,
            )
        })
        .collect();

    // Per-target copy phase and configurations.
    struct Bits {
        resources_phase: String,
        /// (BF id, FR id, prefixed path)
        resource_bfs: Vec<(String, String, String)>,
        config_list: String,
        debug: String,
        release: String,
    }
    let bits: Vec<Bits> = plan
        .targets
        .iter()
        .zip(&groups)
        .map(|(t, group)| {
            let resources_phase = gen.generate(
                "PBXCopyFilesBuildPhase",
                &[name, &t.target_name, RESOURCES_PHASE],
            );
            let resource_bfs = group
                .resources
                .iter()
                .map(|(fr, path)| {
                    (
                        gen.generate("PBXBuildFile", &[name, &t.target_name, RESOURCES_PHASE, fr]),
                        fr.clone(),
                        path.clone(),
                    )
                })
                .collect();
            Bits {
                resources_phase,
                resource_bfs,
                config_list: gen.generate("XCConfigurationList", &[name, &t.target_name]),
                debug: gen.generate("XCBuildConfiguration", &[name, &t.target_name, "Debug"]),
                release: gen.generate("XCBuildConfiguration", &[name, &t.target_name, "Release"]),
            }
        })
        .collect();

    // The app embeds the extensions.
    let embed: Option<(String, Vec<(String, usize)>)> = (plan.targets.len() > 1).then(|| {
        let phase = gen.generate(
            "PBXCopyFilesBuildPhase",
            &[name, &app.target_name, EMBED_PHASE],
        );
        let bfs = product_frs
            .iter()
            .enumerate()
            .skip(1)
            .map(|(i, (_, file))| {
                (
                    gen.generate("PBXBuildFile", &[name, &app.target_name, EMBED_PHASE, file]),
                    i,
                )
            })
            .collect();
        (phase, bfs)
    });

    // Extension dependencies ride on the app target.
    let deps: Vec<(String, String, &XcodeTarget)> = plan
        .targets
        .iter()
        .skip(1)
        .map(|t| {
            let cip = gen.generate(
                "PBXContainerItemProxy",
                &[name, &app.target_name, &t.object_id],
            );
            let td = gen.generate(
                "PBXTargetDependency",
                &[name, &app.target_name, &t.object_id, &cip],
            );
            (cip, td, t)
        })
        .collect();

    let project_list = gen.generate("XCConfigurationList", &[name]);
    let project_debug = gen.generate("XCBuildConfiguration", &[name, "Debug"]);
    let project_release = gen.generate("XCBuildConfiguration", &[name, "Release"]);

    // --- objects -------------------------------------------------------------

    push(
        &mut objects,
        &lspr,
        "XCLocalSwiftPackageReference",
        Some(LSPR_PATH),
        false,
        vec![("relativePath".to_owned(), text(LSPR_PATH))],
    );
    for (id, t) in sppd.iter().zip(&plan.targets) {
        push(
            &mut objects,
            id,
            "XCSwiftPackageProductDependency",
            Some(t.product.as_str()),
            false,
            vec![("productName".to_owned(), text(t.product.clone()))],
        );
    }

    push(
        &mut objects,
        &root_group,
        "PBXGroup",
        None,
        false,
        vec![
            (
                "children".to_owned(),
                Val::List(
                    groups
                        .iter()
                        .zip(&plan.targets)
                        .map(|(g, t)| reference(&g.id, Some(t.product.as_str())))
                        .chain(std::iter::once(reference(
                            &products_group,
                            Some("Products"),
                        )))
                        .collect(),
                ),
            ),
            ("sourceTree".to_owned(), text("<group>")),
        ],
    );
    for (group, target) in groups.iter().zip(&plan.targets) {
        push(
            &mut objects,
            &group.id,
            "PBXGroup",
            Some(target.product.as_str()),
            false,
            vec![
                ("children".to_owned(), Val::List(group.children.clone())),
                ("path".to_owned(), text(target.product.clone())),
                ("sourceTree".to_owned(), text("<group>")),
            ],
        );
        push(
            &mut objects,
            &group.empty,
            "PBXFileReference",
            Some("empty.c"),
            true,
            vec![
                ("path".to_owned(), text("empty.c")),
                ("sourceTree".to_owned(), text("<group>")),
            ],
        );
        push(
            &mut objects,
            &group.info,
            "PBXFileReference",
            Some("Info.plist"),
            true,
            vec![
                ("path".to_owned(), text("Info.plist")),
                ("sourceTree".to_owned(), text("<group>")),
            ],
        );
        for ((fr, file), rel) in group.sources.iter().zip(&plan.sources) {
            push(
                &mut objects,
                fr,
                "PBXFileReference",
                Some(file.as_str()),
                true,
                vec![
                    ("name".to_owned(), text(file.clone())),
                    ("path".to_owned(), text(source_dir(rel))),
                    ("sourceTree".to_owned(), text("SOURCE_ROOT")),
                ],
            );
        }
        for ((fr, path), rel) in group.resources.iter().zip(&plan.resources) {
            let mut entries = vec![("path".to_owned(), text(path.clone()))];
            if root.join(rel).is_dir() {
                entries.push(("explicitFileType".to_owned(), text("folder")));
            }
            entries.push(("sourceTree".to_owned(), text("SOURCE_ROOT")));
            push(
                &mut objects,
                fr,
                "PBXFileReference",
                Some(path),
                true,
                entries,
            );
        }
    }
    push(
        &mut objects,
        &products_group,
        "PBXGroup",
        Some("Products"),
        false,
        vec![
            (
                "children".to_owned(),
                Val::List(
                    product_frs
                        .iter()
                        .map(|(id, file)| reference(id, Some(file.as_str())))
                        .collect(),
                ),
            ),
            ("name".to_owned(), text("Products")),
            ("sourceTree".to_owned(), text("<group>")),
        ],
    );
    for ((fr, file), target) in product_frs.iter().zip(&plan.targets) {
        push(
            &mut objects,
            fr,
            "PBXFileReference",
            Some(file.as_str()),
            true,
            vec![
                (
                    "explicitFileType".to_owned(),
                    text(if target.is_app {
                        "wrapper.application"
                    } else {
                        "wrapper.app-extension"
                    }),
                ),
                ("includeInIndex".to_owned(), Val::Number(0)),
                ("path".to_owned(), text(file.clone())),
                ("sourceTree".to_owned(), text("BUILT_PRODUCTS_DIR")),
            ],
        );
    }

    for (id, fr, file) in &source_bfs {
        let comment = format!("{file} in Sources");
        push(
            &mut objects,
            id,
            "PBXBuildFile",
            Some(comment.as_str()),
            true,
            vec![("fileRef".to_owned(), reference(fr, Some(file)))],
        );
    }
    for (id, i) in &framework_bfs {
        push(
            &mut objects,
            id,
            "PBXBuildFile",
            None,
            true,
            vec![(
                "productRef".to_owned(),
                reference(&sppd[*i], Some(plan.targets[*i].product.as_str())),
            )],
        );
    }
    for bit in &bits {
        for (id, fr, path) in &bit.resource_bfs {
            let comment = format!("{} in {RESOURCES_PHASE}", basename(path));
            push(
                &mut objects,
                id,
                "PBXBuildFile",
                Some(comment.as_str()),
                true,
                vec![("fileRef".to_owned(), reference(fr, Some(path)))],
            );
        }
    }
    if let Some((_, bfs)) = &embed {
        for (id, i) in bfs {
            let comment = format!("{} in {EMBED_PHASE}", product_frs[*i].1);
            push(
                &mut objects,
                id,
                "PBXBuildFile",
                Some(comment.as_str()),
                true,
                vec![
                    (
                        "fileRef".to_owned(),
                        reference(&product_frs[*i].0, Some(product_frs[*i].1.as_str())),
                    ),
                    (
                        "settings".to_owned(),
                        Val::Dict(vec![(
                            "ATTRIBUTES".to_owned(),
                            Val::List(vec![quoted("RemoveHeadersOnCopy")]),
                        )]),
                    ),
                ],
            );
        }
    }

    push(
        &mut objects,
        &sources_phase,
        "PBXSourcesBuildPhase",
        Some("Sources"),
        false,
        vec![
            ("buildActionMask".to_owned(), Val::Number(2147483647)),
            (
                "files".to_owned(),
                Val::List(
                    source_bfs
                        .iter()
                        .map(|(id, _, file)| {
                            let comment = format!("{file} in Sources");
                            reference(id, Some(comment.as_str()))
                        })
                        .collect(),
                ),
            ),
        ],
    );
    push(
        &mut objects,
        &frameworks_phase,
        "PBXFrameworksBuildPhase",
        Some("Frameworks"),
        false,
        vec![
            ("buildActionMask".to_owned(), Val::Number(2147483647)),
            (
                "files".to_owned(),
                Val::List(
                    framework_bfs
                        .iter()
                        .map(|(id, _)| reference(id, None))
                        .collect(),
                ),
            ),
        ],
    );
    for (bit, target) in bits.iter().zip(&plan.targets) {
        push(
            &mut objects,
            &bit.resources_phase,
            "PBXCopyFilesBuildPhase",
            Some(RESOURCES_PHASE),
            false,
            vec![
                ("buildActionMask".to_owned(), Val::Number(2147483647)),
                ("dstPath".to_owned(), text("")),
                ("dstSubfolderSpec".to_owned(), Val::Number(7)),
                (
                    "files".to_owned(),
                    Val::List(
                        bit.resource_bfs
                            .iter()
                            .map(|(id, _, path)| {
                                let comment = format!("{} in {RESOURCES_PHASE}", basename(path));
                                reference(id, Some(comment.as_str()))
                            })
                            .collect(),
                    ),
                ),
                ("name".to_owned(), text(RESOURCES_PHASE)),
            ],
        );
        let cl_comment = format!(
            "Build configuration list for PBXNativeTarget \"{}\"",
            target.target_name
        );
        push(
            &mut objects,
            &bit.config_list,
            "XCConfigurationList",
            Some(cl_comment.as_str()),
            false,
            vec![
                (
                    "buildConfigurations".to_owned(),
                    Val::List(vec![
                        reference(&bit.debug, Some("Debug")),
                        reference(&bit.release, Some("Release")),
                    ]),
                ),
                ("defaultConfigurationIsVisible".to_owned(), Val::Number(0)),
                ("defaultConfigurationName".to_owned(), text("Debug")),
            ],
        );
        for (id, label) in [(&bit.debug, "Debug"), (&bit.release, "Release")] {
            push(
                &mut objects,
                id,
                "XCBuildConfiguration",
                Some(label),
                false,
                vec![
                    ("buildSettings".to_owned(), settings(target)),
                    ("name".to_owned(), text(label)),
                ],
            );
        }
    }
    if let Some((phase, bfs)) = &embed {
        push(
            &mut objects,
            phase,
            "PBXCopyFilesBuildPhase",
            Some(EMBED_PHASE),
            false,
            vec![
                ("buildActionMask".to_owned(), Val::Number(2147483647)),
                ("dstPath".to_owned(), text("")),
                ("dstSubfolderSpec".to_owned(), Val::Number(13)),
                (
                    "files".to_owned(),
                    Val::List(
                        bfs.iter()
                            .map(|(id, i)| {
                                let comment = format!("{} in {EMBED_PHASE}", product_frs[*i].1);
                                reference(id, Some(comment.as_str()))
                            })
                            .collect(),
                    ),
                ),
                ("name".to_owned(), text(EMBED_PHASE)),
            ],
        );
    }

    for (i, target) in plan.targets.iter().enumerate() {
        let bit = &bits[i];
        let mut phases = vec![
            reference(&sources_phase, Some("Sources")),
            reference(&frameworks_phase, Some("Frameworks")),
            reference(&bit.resources_phase, Some(RESOURCES_PHASE)),
        ];
        if let Some((phase, _)) = &embed {
            if target.is_app {
                phases.push(reference(phase, Some(EMBED_PHASE)));
            }
        }
        let dependencies: Vec<Val> = if target.is_app {
            deps.iter()
                .map(|(_, td, t)| reference(td, Some(t.target_name.as_str())))
                .collect()
        } else {
            Vec::new()
        };
        let cl_comment = format!(
            "Build configuration list for PBXNativeTarget \"{}\"",
            target.target_name
        );
        push(
            &mut objects,
            &target.object_id,
            "PBXNativeTarget",
            Some(target.target_name.as_str()),
            false,
            vec![
                (
                    "buildConfigurationList".to_owned(),
                    reference(&bit.config_list, Some(cl_comment.as_str())),
                ),
                ("buildPhases".to_owned(), Val::List(phases)),
                ("buildRules".to_owned(), Val::List(Vec::new())),
                ("dependencies".to_owned(), Val::List(dependencies)),
                ("name".to_owned(), text(target.target_name.clone())),
                (
                    "packageProductDependencies".to_owned(),
                    Val::List(vec![reference(&sppd[i], Some(target.product.as_str()))]),
                ),
                (
                    "product".to_owned(),
                    reference(&product_frs[i].0, Some(product_frs[i].1.as_str())),
                ),
                ("productName".to_owned(), text(target.product.clone())),
            ],
        );
    }

    for (cip, td, target) in &deps {
        push(
            &mut objects,
            cip,
            "PBXContainerItemProxy",
            None,
            false,
            vec![
                (
                    "containerPortal".to_owned(),
                    reference(&project, Some("Project object")),
                ),
                ("proxyType".to_owned(), Val::Number(1)),
                (
                    "remoteGlobalIDString".to_owned(),
                    text(target.object_id.clone()),
                ),
                ("remoteInfo".to_owned(), text(target.target_name.clone())),
            ],
        );
        push(
            &mut objects,
            td,
            "PBXTargetDependency",
            Some(target.target_name.as_str()),
            false,
            vec![
                ("name".to_owned(), text(target.target_name.clone())),
                (
                    "target".to_owned(),
                    reference(&target.object_id, Some(target.target_name.as_str())),
                ),
                ("targetProxy".to_owned(), reference(cip, None)),
            ],
        );
    }

    push(
        &mut objects,
        &project,
        "PBXProject",
        Some("Project object"),
        false,
        vec![
            (
                "attributes".to_owned(),
                Val::Dict(vec![(
                    "TargetAttributes".to_owned(),
                    Val::Dict(
                        plan.targets
                            .iter()
                            .map(|t| (t.object_id.clone(), Val::Dict(Vec::new())))
                            .collect(),
                    ),
                )]),
            ),
            (
                "buildConfigurationList".to_owned(),
                reference(
                    &project_list,
                    Some(format!("Build configuration list for PBXProject \"{name}\"").as_str()),
                ),
            ),
            ("developmentRegion".to_owned(), text("en")),
            ("hasScannedForEncodings".to_owned(), Val::Number(0)),
            ("knownRegions".to_owned(), Val::List(vec![text("en")])),
            ("mainGroup".to_owned(), reference(&root_group, None)),
            (
                "packageReferences".to_owned(),
                Val::List(vec![reference(&lspr, Some(LSPR_PATH))]),
            ),
            ("projectDirPath".to_owned(), text("")),
            ("projectRoot".to_owned(), text("")),
            (
                "targets".to_owned(),
                Val::List(
                    plan.targets
                        .iter()
                        .map(|t| reference(&t.object_id, Some(t.target_name.as_str())))
                        .collect(),
                ),
            ),
        ],
    );

    let project_cl_comment = format!("Build configuration list for PBXProject \"{name}\"");
    push(
        &mut objects,
        &project_list,
        "XCConfigurationList",
        Some(project_cl_comment.as_str()),
        false,
        vec![
            (
                "buildConfigurations".to_owned(),
                Val::List(vec![
                    reference(&project_debug, Some("Debug")),
                    reference(&project_release, Some("Release")),
                ]),
            ),
            ("defaultConfigurationIsVisible".to_owned(), Val::Number(0)),
            ("defaultConfigurationName".to_owned(), text("Debug")),
        ],
    );
    for (id, label) in [(&project_debug, "Debug"), (&project_release, "Release")] {
        push(
            &mut objects,
            id,
            "XCBuildConfiguration",
            Some(label),
            false,
            vec![
                (
                    "buildSettings".to_owned(),
                    Val::Dict(vec![("SDKROOT".to_owned(), text("iphoneos"))]),
                ),
                ("name".to_owned(), text(label)),
            ],
        );
    }

    // --- text ----------------------------------------------------------------

    let mut out = String::from(
        "// !$*UTF8*$!\n\
         {\n\
         \tarchiveVersion = 1;\n\
         \tclasses = {\n\t};\n\
         \tobjectVersion = 77;\n\
         \tobjects = {\n",
    );
    for isa in SECTIONS {
        let mut section: Vec<&Object> = objects.iter().filter(|o| o.isa == *isa).collect();
        if section.is_empty() {
            continue;
        }
        section.sort_by(|a, b| a.id.cmp(&b.id));
        out.push_str(&format!("\n/* Begin {isa} section */\n"));
        for object in section {
            entry(&mut out, object);
        }
        out.push_str(&format!("/* End {isa} section */\n"));
    }
    out.push_str(&format!(
        "\t}};\n\trootObject = {project} /* Project object */;\n}}\n"
    ));
    out
}

/// Build settings for one target's configuration. Debug and Release share
/// them, as XcodePacker writes them.
fn settings(target: &XcodeTarget) -> Val {
    let mut entries: Vec<(String, Val)> = Vec::new();
    if !target.is_app {
        entries.push(("APPLICATION_EXTENSION_API_ONLY".into(), text("YES")));
    }
    if let Some(path) = &target.entitlements {
        // Settings are relative to the project directory, and `LSPR_PATH` is
        // XcodePacker's `fromProjectToRoot`: the way back to the package.
        let path = if Path::new(path).is_absolute() {
            path.clone()
        } else {
            format!("{LSPR_PATH}/{path}")
        };
        entries.push(("CODE_SIGN_ENTITLEMENTS".into(), text(path)));
    }
    entries.push((
        "INFOPLIST_FILE".into(),
        text(format!("{}/Info.plist", target.product)),
    ));
    entries.push((
        "IPHONEOS_DEPLOYMENT_TARGET".into(),
        text(target.deployment_target.clone()),
    ));
    let mut rpaths = vec![text("$(inherited)"), text("@executable_path/Frameworks")];
    if !target.is_app {
        rpaths.push(text("$(PLUGIN_PATHS)/.."));
        rpaths.push(text("@executable_path/../../Frameworks"));
    }
    entries.push(("LD_RUNPATH_SEARCH_PATHS".into(), Val::List(rpaths)));
    if let Some(family) = &target.device_family {
        entries.push(("TARGETED_DEVICE_FAMILY".into(), text(family.clone())));
    }
    entries.push((
        "PRODUCT_BUNDLE_IDENTIFIER".into(),
        text(target.bundle_id.clone()),
    ));
    entries.push(("PRODUCT_NAME".into(), text(target.target_name.clone())));
    Val::Dict(entries)
}

fn push(
    objects: &mut Vec<Object>,
    id: &str,
    isa: &'static str,
    comment: Option<&str>,
    inline: bool,
    mut entries: Vec<(String, Val)>,
) {
    entries.insert(0, ("isa".to_owned(), text(isa)));
    objects.push(Object {
        id: id.to_owned(),
        isa,
        comment: comment.map(str::to_owned),
        inline,
        entries,
    });
}

fn entry(out: &mut String, object: &Object) {
    out.push_str(&format!("\t\t{}", object.id));
    if let Some(comment) = &object.comment {
        out.push_str(&format!(" /* {comment} */"));
    }
    out.push_str(" = ");
    emit(&Val::Dict(object.entries.clone()), object.inline, 2, out);
    out.push_str(";\n");
}

fn tabs(count: usize, out: &mut String) {
    for _ in 0..count {
        out.push('\t');
    }
}

fn emit(val: &Val, inline: bool, depth: usize, out: &mut String) {
    match val {
        Val::Text(text) => out.push_str(&valid_string(text)),
        Val::Quoted(text) => out.push_str(&quoted_str(text)),
        Val::Number(n) => out.push_str(&n.to_string()),
        Val::Ref { id, comment } => {
            out.push_str(id);
            if let Some(comment) = comment {
                out.push_str(&format!(" /* {comment} */"));
            }
        }
        Val::List(items) => {
            if items.is_empty() {
                out.push_str("()");
                return;
            }
            if inline {
                out.push('(');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    emit(item, true, depth, out);
                }
                out.push(')');
            } else {
                out.push_str("(\n");
                for item in items {
                    tabs(depth + 1, out);
                    emit(item, true, depth + 1, out);
                    out.push_str(",\n");
                }
                tabs(depth, out);
                out.push(')');
            }
        }
        Val::Dict(pairs) => {
            if pairs.is_empty() {
                out.push_str("{}");
                return;
            }
            let mut pairs: Vec<&(String, Val)> = pairs.iter().collect();
            pairs.sort_by_key(|(key, _)| (key != "isa", key.as_str()));
            if inline {
                out.push('{');
                for (key, value) in pairs {
                    out.push_str(&valid_string(key));
                    out.push_str(" = ");
                    emit(value, true, depth, out);
                    out.push_str("; ");
                }
                out.push('}');
            } else {
                out.push_str("{\n");
                for (key, value) in pairs {
                    tabs(depth + 1, out);
                    out.push_str(&valid_string(key));
                    out.push_str(" = ");
                    emit(value, false, depth + 1, out);
                    out.push_str(";\n");
                }
                tabs(depth, out);
                out.push('}');
            }
        }
    }
}

/// The escaping Xcode applies inside a quoted string.
fn escaped(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\t', "\\t")
        .replace('\n', "\\n")
}

/// A quoted string, as Xcode writes it.
fn quoted_str(text: &str) -> String {
    format!("\"{}\"", escaped(text))
}

/// `CommentedString.validString`: what Xcode writes bare, what it quotes.
fn valid_string(text: &str) -> String {
    if text.is_empty() {
        return "\"\"".to_owned();
    }
    match text {
        "true" => return "YES".to_owned(),
        "false" => return "NO".to_owned(),
        _ => {}
    }
    let allowed = |b: u8| {
        b == b'_'
            || b == b'$'
            || b == b'-'
            || (46..=57).contains(&b)
            || (65..=90).contains(&b)
            || (97..=122).contains(&b)
    };
    let quote = text.bytes().any(|b| !allowed(b))
        || (text.contains('/') && text.contains("//"))
        || (text.contains('_') && text.contains("___"));
    if quote {
        quoted_str(text)
    } else {
        escaped(text)
    }
}

/// XcodeProj's `ReferenceGenerator`: ids derived from the object's type and
/// identifiers, so the same plan writes the same ids.
#[derive(Default)]
struct Generator {
    seen: HashSet<String>,
}

impl Generator {
    fn generate(&mut self, type_name: &str, identifiers: &[&str]) -> String {
        let acronym: String = type_name
            .replace("PBX", "")
            .replace("XC", "")
            .chars()
            .filter(|c| c.is_ascii_uppercase())
            .collect();
        let mut counter = 1;
        let input = loop {
            let candidate = format!("{acronym}_{type_name}-{}_{counter}", identifiers.join("-"));
            if self.seen.insert(candidate.clone()) {
                break candidate;
            }
            counter += 1;
        };
        hex::encode_upper(Md5::digest(input.as_bytes()))[..24].to_owned()
    }
}
