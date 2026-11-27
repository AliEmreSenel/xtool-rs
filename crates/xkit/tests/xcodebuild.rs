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

/// An entitlements file that names its app group by a build setting, as
/// iSH's `$(PRODUCT_APP_GROUP_IDENTIFIER)` - itself
/// `group.$(ROOT_BUNDLE_IDENTIFIER)` - does, is signed with the group the
/// settings spell, as Xcode signs it: the portal refuses a group named
/// `$(...)`.
#[test]
fn the_entitlements_are_the_projects_own_expanded() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    std::fs::create_dir_all(root.join("App")).unwrap();
    std::fs::copy(
        fixture().parent().unwrap().join("App/Info.plist"),
        root.join("App/Info.plist"),
    )
    .unwrap();
    std::fs::write(
        root.join("App/BuildTest.entitlements"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>com.apple.security.application-groups</key>
	<array>
		<string>$(PRODUCT_APP_GROUP_IDENTIFIER)</string>
	</array>
</dict>
</plist>
"#,
    )
    .unwrap();
    let project_dir = root.join("BuildTest.xcodeproj");
    std::fs::create_dir(&project_dir).unwrap();
    let text = std::fs::read_to_string(fixture().join("project.pbxproj"))
        .unwrap()
        .replace(
            "PRODUCT_NAME = BuildTest;",
            "PRODUCT_NAME = BuildTest; CODE_SIGN_ENTITLEMENTS = App/BuildTest.entitlements; \
             ROOT_BUNDLE_IDENTIFIER = dev.xtool; \
             PRODUCT_APP_GROUP_IDENTIFIER = \"group.$(ROOT_BUNDLE_IDENTIFIER)\";",
        );
    std::fs::write(project_dir.join("project.pbxproj"), text).unwrap();
    let project = pbxproj::Project::open(&project_dir).unwrap();
    let settings = project
        .app_target()
        .unwrap()
        .settings(Some("Debug"), None)
        .unwrap();

    let entitlements = xcodebuild::target_entitlements(&settings)
        .unwrap()
        .expect("the target names an entitlements file");
    assert_eq!(
        entitlements["com.apple.security.application-groups"],
        plist::Value::Array(vec!["group.dev.xtool".into()])
    );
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
        arch: None,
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

    // The intent in `main.swift` is registered from the bundle's App Intents
    // metadata, which the compile's constant values describe.
    let metadata: serde_json::Value = serde_json::from_slice(
        &std::fs::read(app.dir.join("Metadata.appintents/extract.actionsdata"))
            .expect("the bundle's App Intents metadata"),
    )
    .unwrap();
    assert_eq!(metadata["actions"]["Greet"]["title"]["key"], "Greet");
    assert_eq!(
        metadata["actions"]["Greet"]["parameters"][0]["name"],
        "name"
    );
    assert!(app.dir.join("Metadata.appintents/version.json").is_file());
    assert_eq!(metadata["autoShortcuts"][0]["actionIdentifier"], "Greet");
    // The shortcut's phrases, in the model Siri reads: one LZFSE block
    // around the model, which names the app's bundle.
    let model = std::fs::read(app.dir.join("Metadata.appintents/nlu/nlu.lzfse"))
        .expect("the shortcut phrase model");
    assert!(model.starts_with(b"bvx-") && model.ends_with(b"bvx$"));
    assert!(model
        .windows(b"dev.xtool.buildtest".len())
        .any(|w| w == b"dev.xtool.buildtest"));

    // A script's `swift` is this build's shim: the toolchain's driver,
    // with the SDKROOT that poisons its host compiles dropped.
    let swift = std::fs::read_to_string(out.path().join("bin/swift")).unwrap();
    assert!(swift.starts_with("#!/bin/sh"), "{swift}");
    assert!(swift.contains("unset SDKROOT"), "{swift}");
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
        arch: None,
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

#[test]
fn synchronized_media_reaches_the_app_and_ipa_without_an_explicit_resources_phase() {
    let Some(installed) = sdk::DarwinSDK::current().unwrap() else {
        eprintln!("skipped: no Darwin SDK installed");
        return;
    };
    let Ok(tools) = xcodebuild::Tools::find() else {
        eprintln!("skipped: Swift toolchain is not installed");
        return;
    };
    let paths = sdk::SdkPaths::for_triple(&installed.bundle, toolchain::IOS_TRIPLE).unwrap();
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let fixture_root = fixture().parent().unwrap().to_path_buf();
    for file in ["main.swift", "Shader.metal", "App/Info.plist"] {
        let destination = root.join(file);
        std::fs::create_dir_all(destination.parent().unwrap()).unwrap();
        std::fs::copy(fixture_root.join(file), destination).unwrap();
    }
    let project_dir = root.join("BuildTest.xcodeproj");
    std::fs::create_dir(&project_dir).unwrap();
    let text = std::fs::read_to_string(fixture().join("project.pbxproj")).unwrap()
        .replace("objects = {", "objects = { MEDIA = { isa = PBXFileSystemSynchronizedRootGroup; path = Media; sourceTree = SOURCE_ROOT; };")
        .replace("name = BuildTest;", "name = BuildTest; fileSystemSynchronizedGroups = (MEDIA);")
        .replace("AA0000000000000000000A16 /* Resources */,", "");
    std::fs::write(project_dir.join("project.pbxproj"), text).unwrap();
    let media = [
        ("Audio/theme.mp3", "theme.mp3", b"audio payload".as_slice()),
        ("Fonts/Custom.otf", "Custom.otf", b"font payload".as_slice()),
        (
            "Particles/Burst.sks",
            "Burst.sks",
            b"particle payload".as_slice(),
        ),
        (
            "Extra.bundle/Inner/data.json",
            "Extra.bundle/Inner/data.json",
            b"{}".as_slice(),
        ),
        (
            "fr.lproj/Localizable.strings",
            "fr.lproj/Localizable.strings",
            b"\"play\" = \"Jouer\";".as_slice(),
        ),
    ];
    for (source, _, bytes) in media {
        let path = root.join("Media").join(source);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }
    let set = root.join("Media/Images.xcassets/hero.imageset");
    std::fs::create_dir_all(&set).unwrap();
    std::fs::write(
        set.join("Contents.json"),
        r#"{"images":[{"filename":"hero.png","scale":"1x"}]}"#,
    )
    .unwrap();
    let mut png = png::Encoder::new(std::fs::File::create(set.join("hero.png")).unwrap(), 1, 1);
    png.set_color(png::ColorType::Rgb);
    png.write_header()
        .unwrap()
        .write_image_data(&[10, 20, 30])
        .unwrap();
    let mut info = plist::Value::from_file(root.join("App/Info.plist")).unwrap();
    info.as_dictionary_mut().unwrap().insert(
        "UIAppFonts".into(),
        vec![plist::Value::from("Custom.otf")].into(),
    );
    info.to_file_xml(root.join("App/Info.plist")).unwrap();
    let project = pbxproj::Project::open(&project_dir).unwrap();
    let build = xcodebuild::build(&xcodebuild::Request {
        target: project.app_target().unwrap(),
        configuration: Some("Debug".into()),
        sdk: &paths,
        out_dir: &root.join("out"),
        tools: &tools,
        arch: None,
        tool_program: None,
    })
    .unwrap();
    let app = build.app.unwrap();
    let ipa = root.join("BuildTest.ipa");
    xkit::pack::write_ipa(&app, &ipa).unwrap();
    let mut zip = zip::ZipArchive::new(std::fs::File::open(ipa).unwrap()).unwrap();
    for (_, destination, bytes) in media {
        assert_eq!(std::fs::read(app.dir.join(destination)).unwrap(), bytes);
        let mut archived = Vec::new();
        std::io::Read::read_to_end(
            &mut zip
                .by_name(&format!("Payload/BuildTest.app/{destination}"))
                .unwrap(),
            &mut archived,
        )
        .unwrap();
        assert_eq!(archived, bytes);
    }
    let info = plist::Value::from_file(app.dir.join("Info.plist")).unwrap();
    assert_eq!(
        info.as_dictionary().unwrap()["UIAppFonts"]
            .as_array()
            .unwrap()[0]
            .as_string(),
        Some("Custom.otf")
    );
    let car = std::fs::read(app.dir.join("Assets.car")).unwrap();
    let mut archived_car = Vec::new();
    std::io::Read::read_to_end(
        &mut zip.by_name("Payload/BuildTest.app/Assets.car").unwrap(),
        &mut archived_car,
    )
    .unwrap();
    assert_eq!(archived_car, car);
    let image = std::fs::read(app.dir.join("hero.png")).unwrap();
    assert_eq!(image, std::fs::read(set.join("hero.png")).unwrap());
    let mut archived_image = Vec::new();
    std::io::Read::read_to_end(
        &mut zip.by_name("Payload/BuildTest.app/hero.png").unwrap(),
        &mut archived_image,
    )
    .unwrap();
    assert_eq!(archived_image, image);
    let bom = xkit::car::Bom::parse(&car).unwrap();
    assert_eq!(bom.records("FACETKEYS", true).unwrap()[0].0, b"hero");
    assert_eq!(&bom.records("RENDITIONS", true).unwrap()[0].1[..4], b"ISTC");
    assert!(!app.dir.join("Images.xcassets").exists());
    assert!(!app.dir.join("Audio").exists());
}

/// An Xcode 4-era Objective-C app for an iPad 1: `$(ARCHS_STANDARD_32_BIT)`
/// is armv7, the deployment target is iOS 5.0, and the link is Apple's ld64
/// against an SDK that still carries armv7. It runs where both are present -
/// `xtool sdk ld64` and an SDK imported from an older Xcode - and says what
/// it skipped elsewhere.
#[test]
fn builds_an_objective_c_app_for_armv7() {
    let installed = sdk::DarwinSDK::current().expect("the SDK's own record is readable");
    let Some(installed) = installed else {
        eprintln!("skipped: no Darwin SDK installed; run `xtool sdk install <Xcode.xip>`");
        return;
    };
    let Ok(tools) = xcodebuild::Tools::find() else {
        eprintln!("skipped: swiftc and clang are not on this host's PATH");
        return;
    };
    let Ok(ld64) = xkit::ld64::for_arch("armv7") else {
        eprintln!("skipped: no ld64 for armv7; run `xtool sdk ld64`");
        return;
    };
    let Ok(paths) = sdk::SdkPaths::for_arch(&installed.bundle, "armv7", None, &ld64) else {
        eprintln!("skipped: no SDK in the pool carries armv7; import one from an older Xcode");
        return;
    };
    let project = pbxproj::Project::open(
        &Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/LegacyTest/LegacyTest.xcodeproj"),
    )
    .expect("open the fixture");
    let target = project.app_target().unwrap();
    assert_eq!(
        target
            .settings(Some("Release"), Some(&paths.sdk))
            .unwrap()
            .archs(),
        ["armv7"],
        "Xcode 4's 32-bit architecture list"
    );

    let out = tempfile::tempdir().unwrap();
    let build = xcodebuild::build(&xcodebuild::Request {
        target,
        configuration: Some("Release".to_owned()),
        sdk: &paths,
        out_dir: out.path(),
        tools: &tools,
        arch: Some("armv7".to_owned()),
        tool_program: None,
    })
    .expect("build");

    let app = build.app.expect("the app target builds an app bundle");
    let bytes = std::fs::read(app.dir.join("LegacyTest")).expect("the linked executable");
    assert_eq!(xkit::macho::fat_arch_names(&bytes), ["armv7"]);
    let plist = plist::Value::from_file(app.dir.join("Info.plist")).unwrap();
    let d = plist.as_dictionary().unwrap();
    assert_eq!(
        d.str("MinimumOSVersion"),
        Some("5.0"),
        "the project's 5.0, kept as text"
    );
}

/// Xcode's incremental build: a build into a directory a build already
/// wrote runs only the steps whose inputs changed. Unchanged, the app is not
/// compiled or linked again - its binary is the file the first build wrote;
/// an edited source compiles and links again, and the binary is new.
#[test]
fn a_rebuild_runs_only_the_steps_whose_inputs_changed() {
    let Some(installed) = sdk::DarwinSDK::current().unwrap() else {
        eprintln!("skipped: no Darwin SDK installed");
        return;
    };
    let Ok(tools) = xcodebuild::Tools::find() else {
        eprintln!("skipped: Swift toolchain is not installed");
        return;
    };
    let paths = sdk::SdkPaths::for_triple(&installed.bundle, toolchain::IOS_TRIPLE).unwrap();
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let fixture_root = fixture().parent().unwrap().to_path_buf();
    for file in ["main.swift", "Shader.metal", "App/Info.plist"] {
        let destination = root.join(file);
        std::fs::create_dir_all(destination.parent().unwrap()).unwrap();
        std::fs::copy(fixture_root.join(file), destination).unwrap();
    }
    let project_dir = root.join("BuildTest.xcodeproj");
    std::fs::create_dir(&project_dir).unwrap();
    std::fs::copy(
        fixture().join("project.pbxproj"),
        project_dir.join("project.pbxproj"),
    )
    .unwrap();
    let out = root.join("out");
    let build = || {
        let project = pbxproj::Project::open(&project_dir).unwrap();
        xcodebuild::build(&xcodebuild::Request {
            target: project.app_target().unwrap(),
            configuration: Some("Debug".into()),
            sdk: &paths,
            out_dir: &out,
            tools: &tools,
            arch: None,
            tool_program: None,
        })
        .unwrap()
        .app
        .unwrap()
    };
    let modified = |path: &std::path::Path| std::fs::metadata(path).unwrap().modified().unwrap();

    let app = build();
    let binary = app.dir.join("BuildTest");
    let first = modified(&binary);
    let plist = modified(&app.dir.join("Info.plist"));
    let plist_text = std::fs::read_to_string(app.dir.join("Info.plist")).unwrap();

    std::thread::sleep(std::time::Duration::from_millis(20));
    let app = build();
    assert_eq!(
        modified(&binary),
        first,
        "nothing changed, so nothing linked"
    );
    assert_eq!(
        std::fs::read_to_string(app.dir.join("Info.plist")).unwrap(),
        plist_text,
        "the build writes the same Info.plist"
    );
    assert_eq!(
        modified(&app.dir.join("Info.plist")),
        plist,
        "a file the build writes unchanged keeps its time"
    );

    // The archive of an unchanged app is the one already written.
    let ipa = root.join("BuildTest.ipa");
    xcodebuild::write_ipa(&out, &app, &ipa).unwrap();
    let archived = modified(&ipa);
    std::thread::sleep(std::time::Duration::from_millis(20));
    xcodebuild::write_ipa(&out, &app, &ipa).unwrap();
    assert_eq!(modified(&ipa), archived, "the app did not change");

    let source = root.join("main.swift");
    let mut text = std::fs::read_to_string(&source).unwrap();
    text.push_str("\nfunc addedByTheRebuildTest() -> Int { 42 }\n");
    std::fs::write(&source, text).unwrap();
    let app = build();
    assert_ne!(modified(&binary), first, "an edited source links again");
    xcodebuild::write_ipa(&out, &app, &ipa).unwrap();
    assert_ne!(modified(&ipa), archived, "a changed app is archived again");
}

/// Xcode's Debug builds compile Swift file by file: an edit to one source's
/// function body compiles that source again and leaves the objects of the
/// sources it does not reach as the last build wrote them.
#[test]
fn an_edit_compiles_again_only_the_swift_sources_it_reaches() {
    let Some(installed) = sdk::DarwinSDK::current().unwrap() else {
        eprintln!("skipped: no Darwin SDK installed");
        return;
    };
    let Ok(tools) = xcodebuild::Tools::find() else {
        eprintln!("skipped: Swift toolchain is not installed");
        return;
    };
    let paths = sdk::SdkPaths::for_triple(&installed.bundle, toolchain::IOS_TRIPLE).unwrap();
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let fixture_root = fixture().parent().unwrap().to_path_buf();
    for file in ["main.swift", "Shader.metal", "App/Info.plist"] {
        let destination = root.join(file);
        std::fs::create_dir_all(destination.parent().unwrap()).unwrap();
        std::fs::copy(fixture_root.join(file), destination).unwrap();
    }
    std::fs::write(
        root.join("Greeting.swift"),
        "func greeting() -> String { \"hello\" }\n",
    )
    .unwrap();
    // The fixture's project, with `Greeting.swift` beside `main.swift`.
    let text = std::fs::read_to_string(fixture().join("project.pbxproj")).unwrap();
    let mut project = String::new();
    for line in text.lines() {
        project.push_str(line);
        project.push('\n');
        if line.contains("main.swift") {
            project.push_str(
                &line
                    .replace("main.swift", "Greeting.swift")
                    .replace("000A01", "000A08")
                    .replace("000A11", "000A18"),
            );
            project.push('\n');
        }
    }
    let project_dir = root.join("BuildTest.xcodeproj");
    std::fs::create_dir(&project_dir).unwrap();
    std::fs::write(project_dir.join("project.pbxproj"), project).unwrap();
    let out = root.join("out");
    let build = || {
        let project = pbxproj::Project::open(&project_dir).unwrap();
        xcodebuild::build(&xcodebuild::Request {
            target: project.app_target().unwrap(),
            configuration: Some("Debug".into()),
            sdk: &paths,
            out_dir: &out,
            tools: &tools,
            arch: None,
            tool_program: None,
        })
        .unwrap()
        .app
        .unwrap()
    };
    let modified = |path: &std::path::Path| std::fs::metadata(path).unwrap().modified().unwrap();
    let object = |name: &str| {
        let found: Vec<_> = walk(&out)
            .into_iter()
            .filter(|path| path.ends_with(format!("SwiftObjects/{name}")))
            .collect();
        assert_eq!(found.len(), 1, "one object for {name}: {found:?}");
        found[0].clone()
    };

    let app = build();
    let main = object("main.o");
    let greeting = object("Greeting.o");
    let (main_time, greeting_time) = (modified(&main), modified(&greeting));
    let binary = modified(&app.dir.join("BuildTest"));
    assert!(
        app.dir.join("Metadata.appintents").is_dir(),
        "the sources' constant values reach the App Intents metadata"
    );

    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(
        root.join("Greeting.swift"),
        "func greeting() -> String { \"hello again\" }\n",
    )
    .unwrap();
    let app = build();
    assert_ne!(
        modified(&greeting),
        greeting_time,
        "the edited source compiles again"
    );
    assert_eq!(
        modified(&main),
        main_time,
        "a source the edit does not reach is left alone"
    );
    assert_ne!(
        modified(&app.dir.join("BuildTest")),
        binary,
        "the app links again"
    );
}

/// Every file under `root`.
fn walk(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                out.push(path);
            }
        }
    }
    out
}
