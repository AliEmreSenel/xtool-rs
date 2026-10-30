//! The Darwin SDK builder, exercised over a fake Xcode tree.
//!
//! The toolset and macro-server downloads are pointed at local directories with
//! `XTL_TOOLSET_TARBALL` / `XTL_OAM_TARBALL`, so a build runs offline.

use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use xkit::sdk::{self, Overrides};

fn touch(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn xml_plist(entries: &[(&str, &str)]) -> Vec<u8> {
    let body = entries
        .iter()
        .map(|(k, v)| format!("<key>{k}</key><string>{v}</string>"))
        .collect::<String>();
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n<dict>\n{body}\n</dict>\n</plist>\n"
    )
    .into_bytes()
}

/// A miniature Xcode: the toolchain libraries, three platforms with a versioned
/// SDK (and the unversioned symlink Xcode ships), plus files the SDK must drop.
fn fake_xcode(root: &Path) -> PathBuf {
    let app = root.join("Xcode.app");
    touch(&app.join("Contents/Info.plist"), "<plist/>");
    touch(&app.join("Contents/version.plist"), "<plist/>");

    let lib = app.join("Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib");
    touch(&lib.join("swift/README.txt"), "swift libs");
    touch(&lib.join("swift_static/README.txt"), "static libs");
    touch(&lib.join("clang/README.txt"), "clang libs");
    // Replaced with the host's clang resource dir at install time.
    touch(&lib.join("swift/clang/include/float.h"), "intrinsics");
    // Dropped: prebuilt modules at the depth the builder excludes.
    touch(
        &lib.join("swift/macosx/arm64/prebuilt-modules/Swift.swiftmodule/module.swiftinterface"),
        "huge",
    );
    touch(
        &app.join("Contents/Developer/Extra/README.txt"),
        "not wanted",
    );
    touch(&app.join("Contents/Developer/usr/bin/clang"), "not wanted");

    for (platform, prefix) in [
        ("iPhoneOS", "iPhoneOS"),
        ("MacOSX", "MacOSX"),
        ("iPhoneSimulator", "iPhoneSimulator"),
    ] {
        let dir = app.join(format!("Contents/Developer/Platforms/{platform}.platform"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("Info.plist"),
            xml_plist(&[("DeveloperName", platform)]),
        )
        .unwrap();
        let sdks = dir.join("Developer/SDKs");
        std::fs::create_dir_all(&sdks).unwrap();
        let versioned = format!("{prefix}18.2.sdk");
        touch(&sdks.join(&versioned).join("SDKSettings.plist"), "settings");
        touch(
            &sdks
                .join(&versioned)
                .join("System/Library/Frameworks/README"),
            "frameworks",
        );
        std::os::unix::fs::symlink(&versioned, sdks.join(format!("{platform}.sdk"))).unwrap();
        touch(
            &dir.join("Developer/Library/Frameworks/README"),
            "platform frameworks",
        );
        touch(
            &dir.join("Developer/Library/PrivateFrameworks/README"),
            "private",
        );
        touch(&dir.join("Developer/usr/lib/libx.a"), "lib");
    }
    app
}

/// The downloads, served from local directories.
fn overrides(toolset: &Path, macros: &Path) -> sdk::Overrides {
    sdk::Overrides {
        toolset: Some(toolset.to_path_buf()),
        macros: Some(macros.to_path_buf()),
    }
}

/// A toolset directory as the release archive unpacks it.
fn fake_toolset(root: &Path) -> PathBuf {
    let dir = root.join("toolset");
    touch(&dir.join("bin/libtool"), "llvm-lib\n");
    touch(&dir.join("bin/ld64.lld"), "the real lld\n");
    dir
}

/// A macro-server directory as the release archive unpacks it.
fn fake_macros(root: &Path) -> PathBuf {
    let dir = root.join("macros");
    touch(
        &dir.join("info.json"),
        r#"{"plugins":["SwiftMacros","Observation"]}"#,
    );
    touch(&dir.join("OpenAppleMacrosServer"), "#!/bin/sh\n");
    dir
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

fn json(path: &Path) -> serde_json::Value {
    serde_json::from_str(&read(path)).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()))
}

fn is_symlink_to(link: &Path, target: &str) -> bool {
    std::fs::symlink_metadata(link).is_ok_and(|m| m.is_symlink())
        && std::fs::read_link(link).unwrap() == Path::new(target)
}

#[test]
fn the_version_string_names_the_epoch_and_pinned_releases() {
    assert_eq!(
        sdk::current_sdk_version(),
        "epoch=4,darwinTools=1.1.0,oam=1.4.1"
    );
}

#[test]
fn the_filter_keeps_the_toolchain_and_three_platforms() {
    for wanted in [
        "Contents/Developer/Platforms/iPhoneOS.platform/Info.plist",
        "Contents/Developer/Platforms/iPhoneOS.platform/Developer/SDKs/iPhoneOS18.2.sdk/SDKSettings.plist",
        "Contents/Developer/Platforms/iPhoneOS.platform/Developer/Library/Frameworks/XCTest.framework/XCTest",
        "Contents/Developer/Platforms/iPhoneOS.platform/Developer/Library/PrivateFrameworks/XCTestCore.framework/XCTestCore",
        "Contents/Developer/Platforms/iPhoneOS.platform/Developer/usr/lib/libx.a",
        "Contents/Developer/Platforms/MacOSX.platform/Developer/SDKs/MacOSX15.2.sdk/usr/include/stdio.h",
        "Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift/README.txt",
        "Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift_static/macosx/libswiftCore.a",
        "Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/clang/17/include/stddef.h",
        // Installer paths carry a leading `.` and the app bundle.
        "./Xcode.app/Contents/Developer/Platforms/MacOSX.platform/Info.plist",
        "Xcode.app/Contents/Developer/Platforms/MacOSX.platform/Info.plist",
        // Only the *prebuilt-modules* subtree is dropped, and only at depth.
        "Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift/MacOSX.sdk/prebuilt-modules/README",
    ] {
        assert!(sdk::is_wanted(wanted), "wanted: {wanted}");
    }

    // The tree's own root, and the leading components of wanted paths.
    for wanted in ["", "Contents", "Contents/Developer"] {
        assert!(sdk::is_wanted(wanted), "root path: {wanted:?}");
    }

    for unwanted in [
        "Contents/Info.plist",
        "Contents/Developer/Extra/README.txt",
        "Contents/Developer/usr/bin/clang",
        "Contents/Developer/Platforms/iPadOS.platform/Info.plist",
        "Contents/Developer/Platforms/AppleTVOS.platform/Developer/SDKs/tvOS.sdk/Settings.plist",
        "Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/bin/swiftc",
        "Contents/Developer/Toolchains/Other.xctoolchain/usr/lib/swift/README",
        "Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift/macosx/arm64/prebuilt-modules/Swift.swiftmodule/module.swiftinterface",
    ] {
        assert!(!sdk::is_wanted(unwanted), "unwanted: {unwanted}");
    }
}

#[test]
fn a_versioned_sdk_directory_is_found_by_its_prefix() {
    for (name, prefix) in [
        ("iPhoneOS18.2.sdk", "iPhoneOS"),
        ("MacOSX15.2.sdk", "MacOSX"),
        ("iPhoneSimulator26.0.sdk", "iPhoneSimulator"),
    ] {
        assert!(sdk::is_sdk_name(name, prefix), "{name}");
    }
    for (name, prefix) in [
        ("iPhoneOS.sdk", "iPhoneOS"),
        ("iPhoneOS18.sdk", "iPhoneOS"),
        ("iPhoneOS18.2.1.sdk", "iPhoneOS"),
        ("iPhoneOS.dSYM", "iPhoneOS"),
        ("MacOSX.sdk", "MacOSX"),
        // The prefix is part of the pattern, not a free-for-all.
        ("iPhoneOS18.2.sdk", "MacOSX"),
    ] {
        assert!(
            !sdk::is_sdk_name(name, prefix),
            "{name} should not match {prefix}"
        );
    }
}

#[test]
fn swiftpm_config_follows_swifts_own_directory_rule() {
    let home = Path::new("/home/u");
    assert_eq!(
        sdk::swiftpm_dir(&BTreeMap::new(), home).unwrap(),
        PathBuf::from("/home/u/.swiftpm")
    );
    let xdg = BTreeMap::from([("XDG_CONFIG_HOME".to_owned(), "/xdg".to_owned())]);
    assert_eq!(
        sdk::swift_sdks_dir(&xdg, home).unwrap(),
        PathBuf::from("/xdg/swiftpm/swift-sdks")
    );
    // A relative XDG_CONFIG_HOME would silently point at nothing.
    let relative = BTreeMap::from([("XDG_CONFIG_HOME".to_owned(), "xdg".to_owned())]);
    assert!(sdk::swiftpm_dir(&relative, home).is_err());
}

#[test]
fn a_bundle_is_read_as_the_flavour_its_layout_shows() {
    let dir = tempfile::tempdir().unwrap();
    let bundle = dir.path().join("darwin.artifactbundle");
    std::fs::create_dir_all(&bundle).unwrap();

    // No version file, known name: a pre-SwiftPM-layout install.
    let sdk_read = sdk::DarwinSDK::new(&bundle).unwrap();
    assert_eq!(sdk_read.version, "develop");
    assert_eq!(sdk_read.flavor, sdk::Flavor::Legacy);
    assert!(!sdk_read.is_up_to_date());

    std::fs::write(
        bundle.join("darwin-sdk-version.txt"),
        format!("{}\n", sdk::current_sdk_version()),
    )
    .unwrap();
    let sdk_read = sdk::DarwinSDK::new(&bundle).unwrap();
    assert_eq!(sdk_read.flavor, sdk::Flavor::Slim);
    assert!(sdk_read.is_up_to_date());

    std::fs::create_dir_all(bundle.join("Xcode.app")).unwrap();
    assert_eq!(
        sdk::DarwinSDK::new(&bundle).unwrap().flavor,
        sdk::Flavor::Normal
    );

    // An unrelated directory is not a Darwin SDK.
    std::fs::create_dir_all(dir.path().join("Other.bundle")).unwrap();
    assert!(sdk::DarwinSDK::new(&dir.path().join("Other.bundle")).is_none());
}

#[test]
fn an_xip_is_recognised_and_an_xcode_directory_is_validated() {
    let dir = tempfile::tempdir().unwrap();

    let xip = dir.path().join("Xcode.xip");
    std::fs::write(&xip, b"xar!....").unwrap();
    assert!(matches!(
        sdk::Input::detect(&xip).unwrap(),
        sdk::Input::Xip(_)
    ));

    let not_xip = dir.path().join("sdk.tar.gz");
    std::fs::write(&not_xip, b"\x1f\x8b\x08\x00").unwrap();
    let error = sdk::Input::detect(&not_xip).unwrap_err().to_string();
    assert!(
        error.contains("does not appear to be a valid XIP file"),
        "{error}"
    );

    let fake_app = dir.path().join("NotXcode.app");
    std::fs::create_dir_all(&fake_app).unwrap();
    let error = sdk::Input::detect(&fake_app).unwrap_err().to_string();
    assert!(
        error.contains("does not appear to be a version of Xcode"),
        "{error}"
    );

    let app = fake_xcode(dir.path());
    assert!(matches!(
        sdk::Input::detect(&app).unwrap(),
        sdk::Input::App(_)
    ));

    let missing = dir.path().join("gone.app");
    let error = sdk::Input::detect(&missing).unwrap_err().to_string();
    assert!(
        error.contains("Could not read file or directory"),
        "{error}"
    );
}

#[tokio::test]
async fn a_slim_sdk_is_built_from_an_xcode_tree() {
    let dir = tempfile::tempdir().unwrap();
    let toolset = fake_toolset(dir.path());
    let macros = fake_macros(dir.path());

    let app = fake_xcode(dir.path());
    let output = dir.path().join("out/darwin.xtoolsdk");
    let builder = sdk::Builder {
        input: sdk::Input::App(app),
        output: output.clone(),
        arch: sdk::Arch::from_host().unwrap(),
        mode: sdk::Mode::BuildSlim,
        overrides: overrides(&toolset, &macros),
    };
    builder.build().await.unwrap();

    // The toolset: `llvm-lib` is what swift-build looks for, and `ld64.lld` is
    // the trampoline that forwards to the real linker it moved aside.
    let bin = output.join("toolset/bin");
    assert_eq!(read(&bin.join("llvm-lib")), "llvm-lib\n");
    assert!(!bin.join("libtool").exists());
    assert_eq!(read(&bin.join("orig/ld64.lld")), "the real lld\n");
    let trampoline = read(&bin.join("ld64.lld"));
    assert!(trampoline.starts_with("#!/bin/sh"), "{trampoline}");
    assert!(trampoline.contains("exec \"$bin_dir/orig/ld64.lld\" \"$@\""));
    assert!(trampoline.contains("\"$bin_dir/llvm-lib\" -static"));
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        bin.join("ld64.lld")
            .metadata()
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o755
    );

    // The macro server at the bundle root, plus one stub per plugin.
    assert!(output.join("OpenAppleMacrosServer").is_file());
    assert!(!output.join("OpenAppleMacros").exists());
    for plugin in ["SwiftMacros", "Observation"] {
        let stub = output.join(format!("OpenAppleMacrosPlugins/lib{plugin}.so"));
        assert!(stub.is_file(), "{}", stub.display());
        assert_eq!(std::fs::metadata(stub).unwrap().len(), 0);
    }

    // Metadata.
    assert_eq!(json(&output.join("info.json"))["schemaVersion"], "1.0");
    assert_eq!(
        json(&output.join("info.json"))["artifacts"]["darwin"]["type"],
        "swiftSDK"
    );
    assert_eq!(
        json(&output.join("toolset.json"))["linker"]["path"],
        "ld64.lld"
    );
    assert_eq!(
        json(&output.join("toolset.json"))["librarian"]["path"],
        "llvm-lib"
    );
    assert_eq!(
        json(&output.join("toolset.json"))["rootPath"],
        "toolset/bin"
    );
    assert!(
        json(&output.join("toolset.json"))["swiftCompiler"]["extraCLIOptions"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("-use-ld=lld"))
    );
    assert!(
        !json(&output.join("toolset-swb.json"))["swiftCompiler"]["extraCLIOptions"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("-use-ld=lld")),
        "the swift-build backend resolves -use-ld itself"
    );

    let definition = json(&output.join("swift-sdk.json"));
    assert_eq!(definition["schemaVersion"], "4.0");
    let triples = definition["targetTriples"].as_object().unwrap();
    assert_eq!(triples.len(), 5);
    assert_eq!(
        triples["arm64-apple-ios"]["sdkRootPath"],
        "Developer/Platforms/iPhoneOS.platform/Developer/SDKs/iPhoneOS18.2.sdk"
    );
    assert_eq!(
        triples["x86_64-apple-ios-simulator"]["sdkRootPath"],
        "Developer/Platforms/iPhoneSimulator.platform/Developer/SDKs/iPhoneSimulator18.2.sdk"
    );
    assert_eq!(
        triples["arm64-apple-macosx"]["sdkRootPath"],
        "Developer/Platforms/MacOSX.platform/Developer/SDKs/MacOSX18.2.sdk"
    );
    assert_eq!(
        triples["arm64-apple-ios"]["toolsetPaths"][0],
        "toolset.json"
    );
    assert_eq!(
        triples["arm64-apple-ios"]["swiftResourcesPath"],
        "Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift"
    );
    assert_eq!(
        triples["arm64-apple-ios"]["librarySearchPaths"][0],
        "Developer/Platforms/iPhoneOS.platform/Developer/usr/lib"
    );

    assert_eq!(
        read(&output.join("darwin-sdk-version.txt")),
        format!("{}\n", sdk::current_sdk_version())
    );

    // The filtered developer tree.
    let dev = output.join("Developer");
    assert_eq!(
        read(&dev.join("Toolchains/XcodeDefault.xctoolchain/usr/lib/swift/README.txt")),
        "swift libs"
    );
    assert!(dev
        .join("Toolchains/XcodeDefault.xctoolchain/usr/lib/swift_static/README.txt")
        .is_file());
    assert!(dev
        .join("Toolchains/XcodeDefault.xctoolchain/usr/lib/clang/README.txt")
        .is_file());
    assert!(
        !dev.join("Extra").exists(),
        "only the toolchain and platforms survive"
    );
    assert!(
        !dev.join("usr").exists(),
        "Xcode's own usr/bin is not part of an SDK"
    );
    assert!(
        !dev.join(
            "Toolchains/XcodeDefault.xctoolchain/usr/lib/swift/macosx/arm64/prebuilt-modules"
        )
        .exists(),
        "prebuilt modules are excluded"
    );
    assert!(
        !dev.join("Toolchains/XcodeDefault.xctoolchain/usr/lib/swift/clang/include")
            .exists(),
        "the host's clang resource dir is copied in at install"
    );

    for platform in ["iPhoneOS", "MacOSX", "iPhoneSimulator"] {
        let platform_dir = dev.join(format!("Platforms/{platform}.platform"));

        // The platform manifest points Swift at the toolchain and out of codesign.
        let manifest = plist::Value::from_reader(&mut std::io::Cursor::new(
            std::fs::read(platform_dir.join("Info.plist")).unwrap(),
        ))
        .unwrap();
        let root = manifest.as_dictionary().unwrap();
        use xkit::plistx::DictExt;
        assert_eq!(
            root.str("DeveloperName"),
            Some(platform),
            "the patch leaves the manifest alone"
        );
        let defaults = root.dict("DefaultProperties").unwrap();
        assert_eq!(
            defaults.str("SWIFT_RESOURCE_DIR"),
            Some("$(PLATFORM_DIR)/../../Toolchains/XcodeDefault.xctoolchain/usr/lib/swift")
        );
        assert_eq!(
            defaults.str("CLANG_RESOURCE_DIR"),
            Some("$(SWIFT_RESOURCE_DIR)/clang")
        );
        assert_eq!(defaults.str("ALTERNATE_LINKER"), Some("lld"));
        assert_eq!(defaults.str("CODESIGN"), Some("true"));

        // XCTest is linked into the SDK, and the macro server replaces
        // swift-plugin-server.
        let fwks = platform_dir.join(format!(
            "Developer/SDKs/{platform}.sdk/System/Library/Frameworks"
        ));
        assert!(is_symlink_to(
            &fwks.join("XCTest.framework"),
            "../../../../../Library/Frameworks/XCTest.framework"
        ));
        assert!(is_symlink_to(
            &fwks.join("XCTestCore.framework"),
            "../../../../../Library/PrivateFrameworks/XCTestCore.framework"
        ));
        assert!(is_symlink_to(
            &platform_dir.join("Developer/usr/bin/swift-plugin-server"),
            "../../../../../../OpenAppleMacrosServer"
        ));
        assert!(is_symlink_to(
            &platform_dir.join("Developer/usr/lib/swift/host/plugins"),
            "../../../../../../../../OpenAppleMacrosPlugins"
        ));
    }

    // A slim bundle owns its files, and is recognised as a current SDK.
    assert!(!output.join("Xcode.app").exists());
    let built = sdk::DarwinSDK::new(&output).unwrap();
    assert_eq!(built.version, sdk::current_sdk_version());
    assert_eq!(built.flavor, sdk::Flavor::Slim);
    assert!(built.is_up_to_date());
}

#[tokio::test]
async fn a_normal_sdk_keeps_xcode_and_links_its_files_once() {
    let dir = tempfile::tempdir().unwrap();
    let toolset = fake_toolset(dir.path());
    let macros = fake_macros(dir.path());

    let app = fake_xcode(dir.path());
    let output = dir.path().join("normal");
    let builder = sdk::Builder {
        input: sdk::Input::App(app),
        output: output.clone(),
        arch: sdk::Arch::from_host().unwrap(),
        mode: sdk::Mode::BuildNormal,
        overrides: overrides(&toolset, &macros),
    };
    builder.build().await.unwrap();

    // The bundle keeps a copy of Xcode, so the SDK's developer files are links
    // into it rather than a second copy.
    assert!(output.join("Xcode.app/Contents/Info.plist").is_file());
    assert!(output.join("Xcode.app/Contents/version.plist").is_file());
    assert!(output
        .join("Xcode.app/Contents/Developer/Platforms/iPhoneOS.platform/Info.plist")
        .is_file());

    let linked =
        output.join("Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift/README.txt");
    assert_eq!(
        std::fs::metadata(&linked).unwrap().nlink(),
        2,
        "hard-linked into Xcode.app"
    );

    // The copy is untouched: only the SDK's manifest is patched.
    let app_manifest =
        output.join("Xcode.app/Contents/Developer/Platforms/iPhoneOS.platform/Info.plist");
    let manifest = plist::Value::from_reader(&mut std::io::Cursor::new(
        std::fs::read(&app_manifest).unwrap(),
    ))
    .unwrap();
    use xkit::plistx::DictExt;
    assert!(
        manifest
            .as_dictionary()
            .unwrap()
            .dict("DefaultProperties")
            .is_none(),
        "patching the shared inode would have rewritten Xcode's own manifest"
    );

    // Xcode's clang intrinsics stay put in the copy we own.
    assert!(output
        .join("Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift/clang/include/float.h")
        .is_file());

    let built = sdk::DarwinSDK::new(&output).unwrap();
    assert_eq!(
        built.flavor,
        sdk::Flavor::Normal,
        "the Xcode.app copy makes it updatable"
    );
    assert!(built.is_up_to_date());
}

#[tokio::test]
async fn an_installer_input_is_refused_with_the_way_forward() {
    let dir = tempfile::tempdir().unwrap();
    let xip = dir.path().join("Xcode.xip");
    std::fs::write(&xip, b"xar!....").unwrap();
    let builder = sdk::Builder {
        input: sdk::Input::detect(&xip).unwrap(),
        output: dir.path().join("out"),
        arch: sdk::Arch::from_host().unwrap(),
        mode: sdk::Mode::BuildSlim,
        overrides: Overrides::default(),
    };
    let error = builder.build().await.unwrap_err().to_string();
    assert!(error.contains("unpack Xcode.app from the .xip"), "{error}");
}
