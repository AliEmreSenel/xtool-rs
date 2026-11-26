//! The Darwin SDK builder, exercised over a fake Xcode tree.
//!
//! The builder assembles its toolset from the machine's own tools, so the
//! tests that build a whole SDK run on a machine with a Swift toolchain and a
//! Mach-O-capable `lld`, and skip with a note where it has neither.

mod common;

use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use common::*;
use xkit::sdk;

#[test]
fn the_version_string_names_the_epoch() {
    assert_eq!(sdk::current_sdk_version(), "epoch=20");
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
        error.contains("does not appear to be a valid XIP or DMG file"),
        "{error}"
    );

    // A disk image is known by its trailer, the last 512 bytes.
    let dmg = dir.path().join("Xcode_4.6.3.dmg");
    let mut image = vec![0u8; 4096];
    image[4096 - 512..4096 - 508].copy_from_slice(b"koly");
    std::fs::write(&dmg, &image).unwrap();
    assert!(matches!(
        sdk::Input::detect(&dmg).unwrap(),
        sdk::Input::Dmg(_)
    ));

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
    // The toolset is assembled from the machine's own tools, so the build
    // needs the Swift toolchain and a Mach-O-capable lld.
    let Some(lld) = machine_can_build(dir.path()) else {
        return;
    };
    let clang = fake_clang_headers(dir.path());

    let app = fake_xcode(dir.path());
    let output = dir.path().join("out/darwin.xtoolsdk");
    let builder = sdk::Builder {
        input: sdk::Input::App(app),
        output: output.clone(),
        mode: sdk::Mode::BuildSlim,
        overrides: overrides(&clang),
    };
    builder.build().await.unwrap();

    // The toolset, assembled from the machine's tools and nothing fetched.
    // `llvm-lib` is the librarian swift-build's backend runs: a job names its
    // objects with `-filelist` or on the command line, and the file writes
    // the archive with the toolchain's `llvm-ar`. `ld64.lld` is the
    // trampoline over the real linker, and the linker behind it is the
    // machine's Mach-O-capable lld, found by probe and linked in.
    let bin = output.join("toolset/bin");
    let librarian = read(&bin.join("llvm-lib"));
    assert!(librarian.starts_with("#!/bin/sh"), "{librarian}");
    assert!(
        librarian.contains("\"$bin_dir/llvm-ar\" crs"),
        "{librarian}"
    );
    assert!(is_symlink_to(&bin.join("libtool"), "llvm-lib"));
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
    assert_eq!(
        std::fs::canonicalize(bin.join("orig/ld64.lld")).unwrap(),
        std::fs::canonicalize(&lld).unwrap(),
        "the linker the builder found is the linker the bundle runs"
    );

    // The toolchain's binaries answer the names a driver resolves beside the
    // toolset's `swiftc`.
    assert!(std::fs::canonicalize(bin.join("swiftc")).unwrap().is_file());
    assert!(std::fs::canonicalize(bin.join("clang")).unwrap().is_file());

    // The bundle carries no downloaded macro server.
    assert!(!output.join("OpenAppleMacrosServer").exists());
    assert!(!output.join("OpenAppleMacrosPlugins").exists());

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
        json(&output.join("toolset.json"))["swiftCompiler"]["extraCLIOptions"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("-lswiftCore")),
        "the bundle's ld64.lld ignores Swift's autolink metadata for iOS, so
         every Swift link names the runtime libraries itself"
    );
    assert!(
        json(&output.join("toolset.json"))["linker"]["extraCLIOptions"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("-lswiftCore")),
        "a clang link of a Swift app binary needs the same libraries"
    );
    assert!(
        json(&output.join("toolset.json"))["swiftCompiler"]["extraCLIOptions"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("xtool-package")),
        "SwiftBuild's Linux plan carries no package name, so a package's
         `package`-access sources fail to compile"
    );
    assert!(
        !json(&output.join("toolset-swb.json"))["swiftCompiler"]["extraCLIOptions"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("-package-name")),
        "swift-build's job builder drops a toolset's -Xfrontend -package-name
         payload before the compile (measured on the swift-build backend), so
         the name rides the swift build command line (xcodebuild's package
         build): the pair here is dead weight, and its absence is the point"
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
        "Developer/Platforms/iPhoneOS.platform/Developer/SDKs/iPhoneOS18.2.sdk/usr/lib/swift",
        "the SDK's `.tbd` files carry the full ABI, so `-lswiftCore` must find them first"
    );
    assert_eq!(
        triples["arm64-apple-ios"]["librarySearchPaths"][1],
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
    assert_eq!(
        read(&dev.join("Toolchains/XcodeDefault.xctoolchain/usr/lib/swift/clang/include/stdarg.h")),
        "builtin stdarg",
        "the clang builtin headers ride inside the bundle"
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

        // XCTest is linked into the SDK, and xtool's macro server replaces
        // Xcode's macOS binary.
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
        assert_macro_server(&platform_dir);
    }

    // SwiftBuild's Swift jobs name the toolchain's plugin directory under the
    // toolset: the toolchain whose binaries link in above answers, so the
    // macros its compiler carries - Observation and friends - load.
    let toolchain_host = output.join("toolset/lib/swift/host");
    assert!(std::fs::symlink_metadata(&toolchain_host)
        .unwrap()
        .file_type()
        .is_symlink());
    assert!(toolchain_host
        .join("libSwiftInProcPluginServer.so")
        .is_file());
    assert!(toolchain_host
        .join("plugins/libObservationMacros.so")
        .is_file());

    // Links stay links. Xcode's trees chain into themselves, so a walk that
    // followed them copied every SDK twice and ended only where link
    // resolution runs out.
    let sdks = dev.join("Platforms/MacOSX.platform/Developer/SDKs");
    assert!(is_symlink_to(&sdks.join("MacOSX.sdk"), "MacOSX18.2.sdk"));
    let ruby = sdks.join("MacOSX.sdk/System/Library/Frameworks/Ruby.framework");
    assert!(is_symlink_to(&ruby.join("Versions/Current"), "2.6"));
    assert!(is_symlink_to(
        &ruby.join("Headers"),
        "Versions/Current/Headers"
    ));
    assert!(is_symlink_to(
        &ruby.join("Versions/2.6/Headers/ruby/ruby"),
        "."
    ));
    assert_eq!(read(&ruby.join("Versions/2.6/Headers/ruby/st.h")), "st.h");
    assert_eq!(read(&ruby.join("Versions/2.6/Headers/ruby.h")), "ruby.h");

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
    if machine_can_build(dir.path()).is_none() {
        return;
    }
    let clang = fake_clang_headers(dir.path());

    let app = fake_xcode(dir.path());
    let output = dir.path().join("normal");
    let builder = sdk::Builder {
        input: sdk::Input::App(app),
        output: output.clone(),
        mode: sdk::Mode::BuildNormal,
        overrides: overrides(&clang),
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

    // A hard link lands on the link itself, so the tree's layout, down to
    // Ruby.framework's self-referential header link, survives into the SDK.
    let ruby = output.join("Developer/Platforms/MacOSX.platform/Developer/SDKs/MacOSX18.2.sdk/System/Library/Frameworks/Ruby.framework");
    assert!(is_symlink_to(
        &ruby.join("Versions/2.6/Headers/ruby/ruby"),
        "."
    ));
    assert_eq!(
        std::fs::symlink_metadata(ruby.join("Versions/Current"))
            .unwrap()
            .nlink(),
        2,
        "the link itself is hard-linked into Xcode.app"
    );

    // xtool's macro server replaces Xcode's real `swift-plugin-server`
    // binary, and its markers take the place of Xcode's plugin directory.
    let platform_dir = output.join("Developer/Platforms/iPhoneOS.platform");
    assert_macro_server(&platform_dir);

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

/// The platform's macro plugins are xtool's: a marker per module xtool's
/// server answers, in a plugin directory of its own, and a server script
/// that runs this binary's server. Nothing of Xcode's macOS plugins stays.
fn assert_macro_server(platform_dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let plugins = platform_dir.join("Developer/usr/lib/swift/host/plugins");
    assert!(!std::fs::symlink_metadata(&plugins)
        .unwrap()
        .file_type()
        .is_symlink());
    let mut names: Vec<String> = std::fs::read_dir(&plugins)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    let mut expected: Vec<String> = xkit::macros::MODULES
        .iter()
        .map(|m| format!("lib{m}.so"))
        .collect();
    expected.sort();
    assert_eq!(names, expected);
    let server = platform_dir.join("Developer/usr/bin/swift-plugin-server");
    assert_eq!(
        std::fs::read_to_string(&server).unwrap(),
        xkit::macros::server_script(
            &std::env::current_exe().unwrap(),
            xkit::toolchain::swift_binary().ok().as_deref()
        )
    );
    assert_eq!(
        std::fs::metadata(&server).unwrap().permissions().mode() & 0o111,
        0o111
    );
}
