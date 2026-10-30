//! The Xcode project an editor opens: the tree it writes, the object ids it
//! carries, and the quoting the encoder applies.

use std::path::Path;

use xkit::{pack, toolchain, xcodeproject};

mod common;
use common::*;

fn package(dir: &Path) {
    touch(
        &dir.join("Package.swift"),
        "// swift-tools-version: 6.0\n\
         import PackageDescription\n\
         let package = Package(\n\
         \x20   name: \"Foo\",\n\
         \x20   platforms: [.iOS(.v15)],\n\
         \x20   products: [\n\
         \x20       .library(name: \"Foo\", type: .dynamic, targets: [\"Foo\"]),\n\
         \x20   ],\n\
         \x20   targets: [.target(name: \"Foo\")]\n\
         )\n",
    );
    touch(
        &dir.join("xtool.yml"),
        "orgID: com.example\nproduct: Foo\niconPath: Assets/icon.png\nresources:\n  - Assets/data\n  - Assets/other.json\nentitlementsPath: Foo.entitlements\n",
    );
    touch(&dir.join("Sources/Foo/App.swift"), "print(\"hi\")\n");
    touch(&dir.join("Sources/Foo/Other.swift"), "// other\n");
    touch(&dir.join("Assets/data/inner.txt"), "data\n");
    touch(&dir.join("Assets/other.json"), "{}\n");
    touch(&dir.join("Assets/icon.png"), "png\n");
    touch(&dir.join("Foo.entitlements"), "<plist/>");
}

fn generate(dir: &Path) -> xcodeproject::XcodePlan {
    let schema = pack::PackSchema::load_or_default(dir)
        .unwrap()
        .validated()
        .unwrap();
    let min_os = toolchain::swift_deployment_target(dir).unwrap();
    assert_eq!(
        min_os, "15.0",
        "the manifest's .iOS(.v15) is the plan's deployment target"
    );
    let plan = xcodeproject::plan_products(dir, &schema, "Foo", &min_os).unwrap();
    xcodeproject::generate(dir, &plan).unwrap();
    plan
}

fn plist_file(path: &Path) -> plist::Dictionary {
    plist::Value::from_file(path)
        .unwrap()
        .into_dictionary()
        .unwrap()
}

/// Every generated id is an uppercase MD5 cut to 24 hex digits; the schema's
/// `xtool:` ids stay verbatim.
fn assert_generated_ids(pbx: &str) {
    for line in pbx.lines() {
        let Some(rest) = line.strip_prefix("\t\t") else {
            continue;
        };
        if rest.starts_with('\t') || !rest.contains(" = ") {
            continue;
        }
        let id = rest
            .split_once(" =")
            .map(|(id, _)| id)
            .unwrap()
            .split(" /*")
            .next()
            .unwrap();
        if id.starts_with("xtool:") {
            continue;
        }
        assert!(
            id.len() == 24
                && id
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_lowercase()),
            "id {id} is not a generated id"
        );
    }
    let root = pbx
        .split_once("\n\trootObject = ")
        .map(|(_, rest)| rest.split(" /*").next().unwrap())
        .expect("a rootObject line");
    assert_eq!(root.len(), 24, "the project's own id is generated: {root}");
}

#[test]
fn the_project_lands_beside_the_package() {
    let dir = tempfile::tempdir().unwrap();
    package(dir.path());
    let plan = generate(dir.path());
    assert_eq!(plan.targets.len(), 1);
    let tmp = dir.path().join("xtool/.xtool-tmp");

    assert_eq!(read(&tmp.join("Foo/empty.c")), "// leave this file empty\n");

    let app = plist_file(&tmp.join("Foo/Info.plist"));
    for (key, want) in [
        ("CFBundleIdentifier", "com.example.Foo"),
        ("CFBundleExecutable", "Foo"),
        ("CFBundlePackageType", "APPL"),
        ("CFBundleIconFile", "icon"),
        ("MinimumOSVersion", "15.0"),
    ] {
        assert_eq!(app.get(key).unwrap().as_string().unwrap(), want, "{key}");
    }
    assert!(app.contains_key("UILaunchScreen"));
    assert!(
        !app.contains_key("UIDeviceFamily"),
        "the device family moves to TARGETED_DEVICE_FAMILY"
    );

    // The workspace XML is byte-exact: three-space indents, `key = "value"`.
    assert_eq!(
        read(&tmp.join("Foo.xcodeproj/project.xcworkspace/contents.xcworkspacedata")),
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<Workspace\n   version = \"1.0\">\n   <FileRef\n      location = \"self:\">\n   </FileRef>\n</Workspace>\n"
    );
    assert_eq!(
        read(&dir.path().join("xtool/Foo.xcworkspace/contents.xcworkspacedata")),
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<Workspace\n   version = \"1.0\">\n   <FileRef\n      location = \"container:..\">\n   </FileRef>\n   <FileRef\n      location = \"group:.xtool-tmp/Foo.xcodeproj\">\n   </FileRef>\n</Workspace>\n"
    );

    let pbx = read(&tmp.join("Foo.xcodeproj/project.pbxproj"));
    assert!(pbx.starts_with(
        "// !$*UTF8*$!\n{\n\tarchiveVersion = 1;\n\tclasses = {\n\t};\n\tobjectVersion = 77;\n\tobjects = {\n"
    ));
    assert!(pbx.ends_with("/* Project object */;\n}\n"));
    assert_generated_ids(&pbx);

    // Sections arrive in the encoder's order: alphabetical by isa.
    let mut last = 0;
    for isa in [
        "PBXBuildFile",
        "PBXFileReference",
        "PBXFrameworksBuildPhase",
        "PBXGroup",
        "PBXNativeTarget",
        "PBXProject",
        "PBXSourcesBuildPhase",
        "XCBuildConfiguration",
        "XCConfigurationList",
        "XCLocalSwiftPackageReference",
        "XCSwiftPackageProductDependency",
    ] {
        let at = pbx
            .find(&format!("/* Begin {isa} section */"))
            .unwrap_or_else(|| panic!("missing the {isa} section"));
        assert!(at > last, "the {isa} section follows the previous one");
        last = at;
    }

    assert!(
        pbx.contains("\t\txtool:Foo-App /* Foo-App */ = {"),
        "targets keep the schema's id"
    );
    assert!(
        pbx.contains("\"xtool:Foo-App\" = {}"),
        "the id keys TargetAttributes"
    );

    // One shared Sources phase carries the package's Swift files, and the one
    // Frameworks phase carries the product's dependency.
    let count = |needle: &str| pbx.matches(needle).count();
    assert_eq!(
        count("isa = PBXSourcesBuildPhase"),
        1,
        "one shared Sources phase"
    );
    assert_eq!(
        count("isa = PBXFrameworksBuildPhase"),
        1,
        "one shared Frameworks phase"
    );
    assert_eq!(
        count(" in Sources"),
        4,
        "two files, as BFs and as phase entries"
    );
    assert_eq!(count("productRef = "), 1, "the app's product dependency");
    assert_eq!(
        count("in Copy Root Resources"),
        6,
        "data, other.json and the icon"
    );

    // The quoting rules: bytes outside the bare set are quoted, and `../..`
    // is not.
    assert!(pbx.contains("SDKROOT = iphoneos;"));
    assert!(pbx.contains("relativePath = ../..;"));
    assert!(pbx.contains("INFOPLIST_FILE = Foo/Info.plist;"));
    assert!(pbx.contains("TARGETED_DEVICE_FAMILY = \"1,2\";"));
    assert!(pbx.contains("IPHONEOS_DEPLOYMENT_TARGET = 15.0;"));
    assert!(pbx.contains("PRODUCT_BUNDLE_IDENTIFIER = com.example.Foo;"));
    assert!(pbx.contains("CODE_SIGN_ENTITLEMENTS = ../../Foo.entitlements;"));
    assert!(pbx.contains("name = App.swift;"));
    assert!(pbx.contains("path = ../../../Sources/Foo;"));
    assert!(pbx.contains("path = ../../../Assets/icon.png;"));
    assert!(pbx.contains(
        "{isa = PBXFileReference; explicitFileType = folder; path = ../../../Assets/data; sourceTree = SOURCE_ROOT; }"
    ));
    assert!(pbx.contains("\"$(inherited)\","));
    assert!(pbx.contains("\"@executable_path/Frameworks\","));
    assert_eq!(
        count("$(PLUGIN_PATHS)"),
        0,
        "apps do not load plugin frameworks"
    );
    count_eq(
        &pbx,
        "dstSubfolderSpec = 7;",
        1,
        "the copy phase, and nothing embeds extensions",
    );
}

fn count_eq(haystack: &str, needle: &str, want: usize, why: &str) {
    assert_eq!(
        haystack.matches(needle).count(),
        want,
        "count of {needle}: {why}"
    );
}

#[test]
fn regenerating_writes_the_same_bytes() {
    let dir = tempfile::tempdir().unwrap();
    package(dir.path());
    let plan = generate(dir.path());
    let pbx = dir
        .path()
        .join("xtool/.xtool-tmp/Foo.xcodeproj/project.pbxproj");
    let first = std::fs::read_to_string(&pbx).unwrap();
    xcodeproject::generate(dir.path(), &plan).unwrap();
    assert_eq!(
        first,
        std::fs::read_to_string(&pbx).unwrap(),
        "ids derive from the plan, not from the run"
    );
}

#[test]
fn an_extension_gets_its_target_and_the_app_embeds_it() {
    let dir = tempfile::tempdir().unwrap();
    package(dir.path());
    touch(
        &dir.path().join("Sources/Notif/Service.swift"),
        "// the extension\n",
    );
    touch(
        &dir.path().join("App-Info.plist"),
        std::str::from_utf8(&xml_plist(&[("CFBundleDisplayName", "My App")])).unwrap(),
    );
    touch(
        &dir.path().join("Notif-Info.plist"),
        std::str::from_utf8(&xml_plist(&[(
            "NSExtensionPointIdentifier",
            "com.apple.usernotifications.service",
        )]))
        .unwrap(),
    );
    touch(
        &dir.path().join("xtool.yml"),
        &format!(
            "orgID: com.example\nproduct: Foo\niconPath: Assets/icon.png\n\
             infoPath: {}/App-Info.plist\nresources:\n  - Assets/data\n  - Assets/other.json\n\
             entitlementsPath: Foo.entitlements\nextensions:\n  - product: Notif\n    infoPath: {}/Notif-Info.plist\n",
            dir.path().display(),
            dir.path().display()
        ),
    );
    let plan = generate(dir.path());
    assert_eq!(plan.targets.len(), 2);
    assert_eq!(plan.targets[0].object_id, "xtool:Foo-App");
    assert_eq!(plan.targets[1].object_id, "xtool:Notif-Extension");
    assert_eq!(
        plan.targets[1].bundle_id, "com.example.Foo.Notif",
        "an extension's id sits under the app's"
    );
    assert_eq!(
        plan.targets[0].device_family.as_deref(),
        Some("1,2"),
        "UIDeviceFamily became TARGETED_DEVICE_FAMILY"
    );

    let tmp = dir.path().join("xtool/.xtool-tmp");
    let app = plist_file(&tmp.join("Foo/Info.plist"));
    assert_eq!(
        app.get("CFBundleDisplayName").unwrap().as_string().unwrap(),
        "My App",
        "the project's own plist wins"
    );
    let ext = plist_file(&tmp.join("Notif/Info.plist"));
    assert_eq!(
        ext.get("CFBundleIdentifier").unwrap().as_string().unwrap(),
        "com.example.Foo.Notif"
    );
    assert_eq!(
        ext.get("CFBundlePackageType").unwrap().as_string().unwrap(),
        "XPC!"
    );
    assert_eq!(
        ext.get("NSExtensionPointIdentifier")
            .unwrap()
            .as_string()
            .unwrap(),
        "com.apple.usernotifications.service",
        "the project's keys ride along"
    );
    assert!(
        ext.contains_key("NSExtension"),
        "the extension point default"
    );

    let pbx = read(&tmp.join("Foo.xcodeproj/project.pbxproj"));
    assert_generated_ids(&pbx);
    assert!(pbx.contains("\t\txtool:Notif-Extension /* Notif-Extension */ = {"));
    assert!(pbx.contains("\"xtool:Notif-Extension\" = {}"));
    assert!(pbx.contains("APPLICATION_EXTENSION_API_ONLY = YES;"));
    assert!(pbx.contains("dstSubfolderSpec = 13;"), "the embed phase");
    assert!(pbx.contains("ATTRIBUTES = (\"RemoveHeadersOnCopy\")"));
    assert!(pbx.contains("remoteGlobalIDString = \"xtool:Notif-Extension\";"));
    assert!(pbx.contains("name = Notif-Extension;"));
    assert!(pbx.contains("path = Notif-Extension.appex;"));
    assert!(pbx.contains("explicitFileType = wrapper.app-extension;"));
    assert!(pbx.contains("\"$(PLUGIN_PATHS)/..\","));
    assert!(pbx.contains("\"@executable_path/../../Frameworks\","));

    let count = |needle: &str| pbx.matches(needle).count();
    assert_eq!(
        count("isa = PBXSourcesBuildPhase"),
        1,
        "sources stay shared"
    );
    assert_eq!(
        count(" in Sources"),
        6,
        "three files across both products, as BFs and entries"
    );
    assert_eq!(count("productRef = "), 2, "both products are dependencies");
    assert_eq!(
        count("in Embed App Extensions"),
        2,
        "the app embeds the appex, once as a BF and once in the phase"
    );
    assert_eq!(count("isa = PBXTargetDependency"), 1);
    assert_eq!(count("isa = PBXContainerItemProxy"), 1);
    assert_eq!(
        count("dstSubfolderSpec = 7;"),
        2,
        "one copy phase per target"
    );
    assert_eq!(
        count("APPLICATION_EXTENSION_API_ONLY = YES;"),
        2,
        "Debug and Release"
    );
}
