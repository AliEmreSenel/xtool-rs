//! Reading a real Xcode project, checked against a copy of NetDisplay's
//! `project.pbxproj` (`tests/fixtures/NetDisplay.pbxproj`).
//!
//! NetDisplay is a plain iOS app target: Swift and C sources, a Metal shader
//! source, 13 SDK frameworks plus a static libsodium, a hand-written
//! Info.plist with `$(VAR)` substitutions, a bridging header, and search paths
//! that reach outside the project directory.

use std::path::{Path, PathBuf};

use xkit::pbxproj::{FileType, Link, PhaseKind, Project};

const SDK: &str = "/sdk/iPhoneOS.sdk";

fn project() -> Project {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/NetDisplay.pbxproj");
    Project::open(&path).expect("the fixture parses")
}

#[test]
fn all_digit_object_ids_preserve_the_project_graph() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/BuildTest/BuildTest.xcodeproj/project.pbxproj");
    // These fixture ids share a prefix. Replacing its hex letters makes every
    // id numeric, with enough leading zeroes to fit in an integer.
    let text = std::fs::read_to_string(&path)
        .unwrap()
        .replace("AA0000000000000000000A", "0000000000000000000000");
    let project = Project::parse(&text, &path).expect("numeric object ids parse");
    assert_eq!(project.configuration_names(), ["Debug", "Release"]);
    let target = project.app_target().unwrap();
    assert_eq!(target.name(), "BuildTest");
    assert_eq!(target.product_file_name().as_deref(), Some("BuildTest.app"));
    let settings = target.settings(Some("Debug"), None).unwrap();
    assert_eq!(settings.bundle_id().as_deref(), Some("dev.xtool.buildtest"));
    let sources = target.sources(&settings);
    assert_eq!(sources.len(), 2);
    assert!(sources.iter().any(|s| s.path.ends_with("main.swift")));
    assert!(sources.iter().any(|s| s.path.ends_with("Shader.metal")));
    assert_eq!(target.resources(&settings).len(), 1);
}

#[test]
fn the_project_and_its_single_app_target() {
    let project = project();
    assert_eq!(project.name(), "NetDisplay");
    // A raw pbxproj file sits at SRCROOT; a .xcodeproj sits above it.
    assert!(project.src_root().ends_with("tests/fixtures"));

    let targets = project.targets();
    assert_eq!(targets.len(), 1);
    let target = targets[0].clone();
    assert_eq!(target.name(), "NetDisplay");
    assert!(target.is_app());
    assert_eq!(target.product_type(), "com.apple.product-type.application");
    assert_eq!(
        target.product_file_name().as_deref(),
        Some("NetDisplay.app")
    );
    assert!(target.dependencies().is_empty());
    assert!(target.scripts().is_empty());

    assert_eq!(project.configuration_names(), ["Debug", "Release"]);
    assert_eq!(project.default_configuration().as_deref(), Some("Release"));
    assert_eq!(target.default_configuration().as_deref(), Some("Release"));

    let phases = target.phases();
    assert_eq!(
        phases.iter().flat_map(|p| p.kind()).count(),
        3,
        "sources, frameworks and resources"
    );
    assert!(target.phase(PhaseKind::Sources).is_some());
    assert!(target.phase(PhaseKind::Frameworks).is_some());
    assert!(target.phase(PhaseKind::Resources).is_some());
    assert!(target.phase(PhaseKind::ShellScript).is_none());
}

#[test]
fn settings_merge_target_over_project_per_configuration() {
    let project = project();
    let target = project.app_target().unwrap();
    let sdk = Path::new(SDK);

    let debug = target.settings(Some("Debug"), Some(sdk)).unwrap();
    assert_eq!(debug.configuration(), "Debug");
    assert_eq!(
        debug.bundle_id().as_deref(),
        Some("io.github.aliemresenel.netdisplay")
    );
    assert_eq!(debug.product_name(), "NetDisplay");
    assert_eq!(debug.executable_name(), "NetDisplay");
    assert_eq!(debug.deployment_target(), "17.0");
    assert_eq!(debug.sdk_setting(), "iphoneos");
    assert_eq!(debug.archs(), ["arm64"]);
    assert_eq!(debug.swift_version(), "5.0");
    assert_eq!(debug.marketing_version().as_deref(), Some("1.0.0"));
    assert_eq!(debug.current_project_version().as_deref(), Some("1"));
    assert_eq!(debug.targeted_device_family(), ["1"]);
    assert_eq!(debug.c_language_standard().as_deref(), Some("gnu11"));
    assert_eq!(
        debug.swift_conditions(),
        ["DEBUG"],
        "a project-level Debug setting"
    );
    assert_eq!(debug.swift_optimization().as_deref(), Some("-Onone"));
    assert_eq!(debug.gcc_optimization().as_deref(), Some("0"));
    assert_eq!(debug.debug_info_format().as_deref(), Some("dwarf"));
    assert!(
        !debug.code_signing_allowed(),
        "the project signs itself, on the device"
    );
    assert_eq!(debug.app_icon_name().as_deref(), Some("AppIcon"));

    let release = target.settings(Some("Release"), Some(sdk)).unwrap();
    assert_eq!(release.swift_optimization().as_deref(), Some("-O"));
    assert_eq!(release.gcc_optimization().as_deref(), Some("s"));
    assert_eq!(
        release.debug_info_format().as_deref(),
        Some("dwarf-with-dsym")
    );
    assert!(
        release.swift_conditions().is_empty(),
        "Debug's conditions do not leak into Release"
    );
}

#[test]
fn file_path_settings_resolve_against_srcroot() {
    let project = project();
    let target = project.app_target().unwrap();
    let settings = target
        .settings(Some("Debug"), Some(Path::new(SDK)))
        .unwrap();
    let root = settings.src_root();

    assert_eq!(
        settings.info_plist(),
        Some(root.join("App/Info.plist")),
        "INFOPLIST_FILE is SRCROOT-relative"
    );
    assert_eq!(
        settings.bridging_header(),
        Some(root.join("Native/NetDisplay-Bridging-Header.h"))
    );

    let paths = settings.header_search_paths();
    let expected = [
        root.join("../src"),
        root.join("Native"),
        root.join("build/sodium/iphoneos-arm64/include"),
    ];
    let expected = expected.map(|p| p.to_string_lossy().into_owned());
    assert_eq!(
        paths, expected,
        "$(SRCROOT) expands and the empty $(inherited) layer adds no word"
    );
    assert_eq!(
        settings.library_search_paths(),
        [root
            .join("build/sodium/iphoneos-arm64/lib")
            .to_string_lossy()
            .into_owned()],
    );
    assert_eq!(
        settings.runpath_search_paths(),
        ["@executable_path/Frameworks"]
    );
}

#[test]
fn sources_are_resolved_by_kind() {
    let project = project();
    let target = project.app_target().unwrap();
    let settings = target
        .settings(Some("Debug"), Some(Path::new(SDK)))
        .unwrap();
    let sources = target.sources(&settings);

    let count = |kind: FileType| sources.iter().filter(|s| s.kind == kind).count();
    assert_eq!(count(FileType::Swift), 20, "App/ and Core/ Swift files");
    assert_eq!(
        count(FileType::C),
        3,
        "two ../src files and Native/NDNative.c"
    );
    assert_eq!(count(FileType::Metal), 1);
    assert_eq!(sources.len(), 24);

    let root = settings.src_root();
    let has = |rel: &Path| {
        let want = xkit::pbxproj::normalize(&root.join(rel));
        sources.iter().any(|s| s.path == want)
    };
    assert!(
        has(Path::new("../src/crypto.c")),
        "a source outside the project directory resolves"
    );
    assert!(has(Path::new("../src/frame_receiver.c")));
    assert!(has(Path::new("Native/NDNative.c")));
    assert!(has(Path::new("App/NetDisplayApp.swift")));
    assert!(has(Path::new("App/Viewer.metal")));
}

#[test]
fn links_split_sdk_frameworks_from_code_on_disk() {
    let project = project();
    let target = project.app_target().unwrap();
    let settings = target
        .settings(Some("Debug"), Some(Path::new(SDK)))
        .unwrap();
    let links = target.links(&settings);

    let mut frameworks = Vec::new();
    let mut static_libs = Vec::new();
    for link in &links {
        match link {
            Link::Framework { name, weak } => {
                assert!(!weak);
                frameworks.push(name.clone());
            }
            Link::StaticLibrary(path) => static_libs.push(path.clone()),
            other => panic!("unexpected link {other:?}"),
        }
    }
    assert_eq!(frameworks.len(), 13);
    for expected in [
        "UIKit",
        "SwiftUI",
        "Foundation",
        "Metal",
        "MetalKit",
        "QuartzCore",
    ] {
        assert!(frameworks.contains(&expected.to_owned()), "{expected}");
    }
    assert_eq!(
        static_libs,
        vec![settings
            .src_root()
            .join("build/sodium/iphoneos-arm64/lib/libsodium.a")]
    );
}

#[test]
fn resources_are_resolved() {
    let project = project();
    let target = project.app_target().unwrap();
    let settings = target
        .settings(Some("Debug"), Some(Path::new(SDK)))
        .unwrap();
    let resources = target.resources(&settings);
    let root = settings.src_root();
    let kinds: Vec<(PathBuf, FileType)> =
        resources.iter().map(|r| (r.path.clone(), r.kind)).collect();
    assert!(kinds
        .iter()
        .any(|(p, k)| *k == FileType::AssetCatalog && *p == root.join("App/Assets.xcassets")));
    assert!(kinds
        .iter()
        .any(|(p, k)| *k == FileType::Plist && *p == root.join("App/PrivacyInfo.xcprivacy")));
    assert_eq!(resources.len(), 2);
}

#[test]
fn sdk_root_files_resolve_inside_the_sdk() {
    let project = project();
    let target = project.app_target().unwrap();
    // Without an SDK directory, SDKROOT references resolve to nothing, and the
    // frameworks phase reports only the code that is on disk.
    let settings = target.settings(Some("Debug"), None).unwrap();
    let links = target.links(&settings);
    assert_eq!(links.len(), 1, "only libsodium.a survives without an SDK");
    assert!(matches!(links[0], Link::StaticLibrary(_)));
}

#[test]
fn a_configuration_a_project_does_not_have_falls_back_to_its_default() {
    let project = project();
    let target = project.app_target().unwrap();
    let sdk = Path::new(SDK);

    // One large app ships as `App Store Release` and has no `Release` at all, so
    // a build that asks for `Release` runs each target's default. Falling back
    // to the list's first entry — Debug here — builds a shipping app with
    // `-D DEBUG`, `-Onone`, and every `$(CONFIGURATION)` path in the Debug tree.
    let asked = target
        .settings(Some("App Store Release"), Some(sdk))
        .unwrap();
    assert_eq!(
        asked.configuration(),
        "Release",
        "the list's default, not its first entry"
    );
    assert_eq!(asked.swift_optimization().as_deref(), Some("-O"));
    assert!(
        asked.swift_conditions().is_empty(),
        "Debug's conditions do not leak into the default configuration"
    );

    // A name the list does have is the name it runs, default notwithstanding.
    let debug = target.settings(Some("Debug"), Some(sdk)).unwrap();
    assert_eq!(debug.configuration(), "Debug");
}

#[test]
fn module_names_expand_in_scene_delegate_names_and_the_build_environment() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/BuildTest/BuildTest.xcodeproj/project.pbxproj");
    let text = std::fs::read_to_string(&path)
        .unwrap()
        .replace("PRODUCT_NAME = BuildTest;", "PRODUCT_NAME = \"My App\";");
    let project = Project::parse(&text, &path).unwrap();
    let target = project.app_target().unwrap();
    let settings = target.settings(Some("Debug"), None).unwrap();
    assert_eq!(
        settings.get("PRODUCT_MODULE_NAME").as_deref(),
        Some("My_App")
    );
    assert_eq!(
        settings.expand("$(PRODUCT_MODULE_NAME).SceneDelegate", 0),
        "My_App.SceneDelegate"
    );
    assert_eq!(
        settings
            .environment()
            .get("PRODUCT_MODULE_NAME")
            .map(String::as_str),
        Some("My_App")
    );
    let text = text.replace(
        "PRODUCT_NAME = \"My App\";",
        "PRODUCT_NAME = \"My App\"; PRODUCT_MODULE_NAME = CustomModule;",
    );
    let project = Project::parse(&text, &path).unwrap();
    assert_eq!(
        project
            .app_target()
            .unwrap()
            .settings(Some("Debug"), None)
            .unwrap()
            .get("PRODUCT_MODULE_NAME")
            .as_deref(),
        Some("CustomModule")
    );
}
