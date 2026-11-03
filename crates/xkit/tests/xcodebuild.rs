//! Building a `.xcodeproj`: the settings a build reads, and with a real
//! toolchain and SDK, a Swift app compiled, linked and bundled for a device.

use std::path::{Path, PathBuf};

use xkit::plistx::DictExt;
use xkit::{pbxproj, sdk, toolchain, xcodebuild};

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/BuildTest/BuildTest.xcodeproj")
}

fn project() -> pbxproj::Project {
    pbxproj::Project::open(&fixture()).expect("open the fixture")
}

#[test]
fn the_fixture_target_is_an_app() {
    let project = project();
    let target = project.app_target().unwrap();
    assert_eq!(target.name(), "BuildTest");
    assert_eq!(target.product_file_name().as_deref(), Some("BuildTest.app"));

    let settings = target.settings(Some("Release"), None).unwrap();
    assert_eq!(settings.configuration(), "Release");
    assert_eq!(settings.bundle_id().as_deref(), Some("dev.xtool.buildtest"));
    assert_eq!(settings.deployment_target(), "17.0");
    assert_eq!(settings.archs(), ["arm64"]);
    assert_eq!(settings.swift_optimization().as_deref(), Some("-O"));
    let sources = target.sources(&settings);
    assert_eq!(sources.len(), 2);
    assert_eq!(sources[0].kind, pbxproj::FileType::Swift);
    assert_eq!(sources[1].kind, pbxproj::FileType::Metal);
    assert_eq!(
        settings.info_plist().unwrap().file_name().unwrap(),
        "Info.plist"
    );
}

#[test]
fn the_bundle_plist_is_the_projects_own_expanded() {
    let project = project();
    let target = project.app_target().unwrap();
    let settings = target.settings(Some("Release"), None).unwrap();
    let plist = xcodebuild::app_info_plist(&settings, None, None).unwrap();
    // The project's $(VAR) settings are the build's values.
    assert_eq!(plist.str("CFBundleExecutable"), Some("BuildTest"));
    assert_eq!(plist.str("CFBundleIdentifier"), Some("dev.xtool.buildtest"));
    assert_eq!(plist.str("CFBundleName"), Some("BuildTest"));
    // The keys the plist declares keep their own values.
    assert_eq!(plist.str("CFBundleShortVersionString"), Some("1.0"));
    assert_eq!(plist.str("CFBundleDevelopmentRegion"), Some("en"));
    // The keys iOS insists on, and an app's package type.
    assert_eq!(plist.str("CFBundlePackageType"), Some("APPL"));
    assert_eq!(plist.str("MinimumOSVersion"), Some("17.0"));
    assert_eq!(plist.str("DTPlatformName"), Some("iphoneos"));
    assert!(plist.contains_key("LSRequiresIPhoneOS"));
    assert!(plist.contains_key("UILaunchScreen"));
}

/// The pipeline end to end: compile, link and bundle a Swift app for arm64 iOS
/// with the toolchain and Darwin SDK `xtool setup` reports. Cold, this builds
/// the SDK's Swift interfaces first, which takes minutes. It runs on every
/// host that carries its tools - the SDK's installation and a `swiftc` on the
/// `PATH` - and says what it skipped on one that does not.
#[test]
fn builds_a_swift_app_for_the_device() {
    let installed = sdk::DarwinSDK::current().expect("the SDK's own record is readable");
    let Some(installed) = installed else {
        eprintln!("skipped: no Darwin SDK installed; run `xtool sdk install <Xcode.xip>`");
        return;
    };
    let Ok(tools) = xcodebuild::Tools::find() else {
        eprintln!("skipped: swiftc and clang are not on this host's PATH");
        return;
    };
    let paths = sdk::SdkPaths::for_triple(&installed.bundle, toolchain::IOS_TRIPLE).unwrap();
    let project = project();
    let target = project.app_target().unwrap();

    let out = tempfile::tempdir().unwrap();
    let build = xcodebuild::build(&xcodebuild::Request {
        target,
        configuration: Some("Release".to_owned()),
        sdk: &paths,
        out_dir: out.path(),
        tools: &tools,
        // The library test runs the tools in process.
        tool_program: None,
    })
    .expect("build");

    let app = build.app.expect("the app target builds an app bundle");
    let binary = app.dir.join("BuildTest");
    let bytes = std::fs::read(&binary).expect("the linked executable");
    // Mach-O 64-bit, little-endian.
    assert_eq!(&bytes[..4], &[0xcf, 0xfa, 0xed, 0xfe]);

    let plist = plist::Value::from_file(app.dir.join("Info.plist")).unwrap();
    let d = plist.as_dictionary().unwrap();
    assert_eq!(d.str("CFBundleIdentifier"), Some("dev.xtool.buildtest"));
    assert_eq!(d.str("CFBundleExecutable"), Some("BuildTest"));
    // The Info.plist is the project's, not a generated one.
    assert_eq!(d.str("CFBundleDevelopmentRegion"), Some("en"));
}

/// The Metal path end to end: the fixture's `.metal` source compiles to an
/// AIR module, and `metallib` links it into the app bundle as an entry
/// named for the kernel inside. Gated on the same tools as the Swift build.
#[test]
fn builds_the_metal_shader_into_the_apps_metallib() {
    let installed = sdk::DarwinSDK::current().expect("the SDK's own record is readable");
    let Some(installed) = installed else {
        eprintln!("skipped: no Darwin SDK installed; run `xtool sdk install <Xcode.xip>`");
        return;
    };
    let Ok(tools) = xcodebuild::Tools::find() else {
        eprintln!("skipped: swiftc and clang are not on this host's PATH");
        return;
    };
    let paths = sdk::SdkPaths::for_triple(&installed.bundle, toolchain::IOS_TRIPLE).unwrap();
    let project = project();
    let target = project.app_target().unwrap();

    let out = tempfile::tempdir().unwrap();
    let build = xcodebuild::build(&xcodebuild::Request {
        target,
        configuration: Some("Release".to_owned()),
        sdk: &paths,
        out_dir: out.path(),
        tools: &tools,
        // The library test runs the tools in process.
        tool_program: None,
    })
    .expect("build");

    let app = build.app.expect("the app target builds an app bundle");
    let bytes = std::fs::read(app.dir.join("default.metallib")).expect("the metallib");
    let archive = xkit::metal::parse(&bytes).expect("the metallib reads back");
    // One entry, named for the kernel the module carries.
    assert_eq!(archive.shaders.len(), 1);
    assert_eq!(archive.shaders[0].name, "fillKernel");
    assert!(archive.shaders[0].air.starts_with(xkit::metal::AIR_MAGIC));
    assert_eq!(
        xkit::air::module_names(&archive.shaders[0].air).expect("the module reads"),
        ["fillKernel"]
    );
}
