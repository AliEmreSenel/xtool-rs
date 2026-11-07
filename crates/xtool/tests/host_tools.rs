//! Host command compatibility, with all mutable state isolated per process.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn command(program: &str, home: &Path) -> Command {
    let mut command = Command::new(program);
    command.env("XTOOL_HOME", home).env_remove("DEVELOPER_DIR");
    command
}

fn success(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn developer(root: &Path, name: &str, version: &str) -> (PathBuf, PathBuf) {
    let app = root.join(name);
    let dev = app.join("Contents/Developer");
    let sdk = dev.join(format!(
        "Platforms/iPhoneOS.platform/Developer/SDKs/iPhoneOS{version}.sdk"
    ));
    std::fs::create_dir_all(&sdk).unwrap();
    (app, sdk)
}

#[test]
fn selection_persists_overrides_sdk_queries_and_resets_without_system_changes() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("config");
    let (app, sdk) = developer(temp.path(), "First Xcode.app", "18.0");
    let dev = app.join("Contents/Developer");
    let (other, other_sdk) = developer(temp.path(), "Other Xcode.app", "27.1");
    let select = env!("CARGO_BIN_EXE_xtool");
    let xcrun = select;
    success(
        command(select, &home)
            .arg("xcode-select")
            .arg("--switch")
            .arg(&app)
            .output()
            .unwrap(),
    );
    assert_eq!(
        success(
            command(select, &home)
                .arg("xcode-select")
                .arg("-p")
                .output()
                .unwrap()
        )
        .trim(),
        dev.to_str().unwrap()
    );
    assert_eq!(
        success(
            command(xcrun, &home)
                .arg("xcrun")
                .args(["--sdk", "iphoneos", "--show-sdk-path"])
                .output()
                .unwrap()
        )
        .trim(),
        sdk.to_str().unwrap()
    );
    assert_eq!(
        success(
            command(xcrun, &home)
                .arg("xcrun")
                .args(["--show-sdk-version"])
                .output()
                .unwrap()
        ),
        "18.0\n"
    );
    assert_eq!(
        success(
            command(select, &home)
                .arg("xcode-select")
                .env("DEVELOPER_DIR", &other)
                .arg("-p")
                .output()
                .unwrap()
        )
        .trim(),
        other.join("Contents/Developer").to_str().unwrap()
    );
    assert_eq!(
        success(
            command(xcrun, &home)
                .arg("xcrun")
                .env("DEVELOPER_DIR", &other)
                .args(["--show-sdk-path"])
                .output()
                .unwrap()
        )
        .trim(),
        other_sdk.to_str().unwrap()
    );
    // Failed changes leave the old selection standing.
    assert!(!command(select, &home)
        .arg("xcode-select")
        .arg("--switch")
        .arg(temp.path().join("missing"))
        .output()
        .unwrap()
        .status
        .success());
    assert!(!command(select, &home)
        .arg("xcode-select")
        .args(["--reset", "--switch"])
        .arg(&other)
        .output()
        .unwrap()
        .status
        .success());
    assert_eq!(
        success(
            command(xcrun, &home)
                .arg("xcrun")
                .args(["xcode-select", "-p"])
                .output()
                .unwrap()
        )
        .trim(),
        dev.to_str().unwrap()
    );
    assert!(!command(select, &home)
        .arg("xcode-select")
        .env("DEVELOPER_DIR", temp.path().join("missing"))
        .arg("-p")
        .output()
        .unwrap()
        .status
        .success());
    success(
        command(select, &home)
            .arg("xcode-select")
            .arg("--reset")
            .output()
            .unwrap(),
    );
    assert!(!home.join("developer-directory.json").exists());
    success(
        command(select, &home)
            .arg("xcode-select")
            .arg("-r")
            .output()
            .unwrap(),
    );
}

#[test]
fn selection_help_and_install_guidance_need_no_sdk() {
    let temp = tempfile::tempdir().unwrap();
    let select = env!("CARGO_BIN_EXE_xtool");
    assert!(success(
        command(select, temp.path())
            .arg("xcode-select")
            .arg("--help")
            .output()
            .unwrap()
    )
    .contains("DEVELOPER_DIR"));
    assert!(success(
        command(select, temp.path())
            .arg("xcode-select")
            .arg("--version")
            .output()
            .unwrap()
    )
    .starts_with("xcode-select version xtool-"));
    let output = command(select, temp.path())
        .arg("xcode-select")
        .arg("--install")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("xtool sdk install"));
    assert!(!command(select, temp.path())
        .arg("xcode-select")
        .arg("--switch")
        .output()
        .unwrap()
        .status
        .success());
}

#[test]
fn sw_vers_reports_explicit_metadata_and_rejects_bad_requests() {
    let temp = tempfile::tempdir().unwrap();
    let plist = temp.path().join("SystemVersion.plist");
    std::fs::write(
        &plist,
        r#"<?xml version="1.0"?><plist version="1.0"><dict>
      <key>ProductName</key><string>macOS</string>
      <key>ProductVersion</key><string>15.4</string>
      <key>ProductBuildVersion</key><string>24E214</string>
      <key>ProductVersionExtra</key><string>(a)</string>
    </dict></plist>"#,
    )
    .unwrap();
    let sw = env!("CARGO_BIN_EXE_xtool");
    for (args, expected) in [
        (
            vec![],
            "ProductName:\tmacOS\nProductVersion:\t15.4\nBuildVersion:\t24E214\n",
        ),
        (vec!["-productName"], "macOS\n"),
        (vec!["-productVersion"], "15.4\n"),
        (vec!["-buildVersion"], "24E214\n"),
        (vec!["-productVersionExtra"], "(a)\n"),
    ] {
        assert_eq!(
            success(
                command(sw, temp.path())
                    .arg("sw_vers")
                    .env("XTOOL_SYSTEM_VERSION_PLIST", &plist)
                    .args(args)
                    .output()
                    .unwrap()
            ),
            expected
        );
    }
    assert_eq!(
        success(
            command(env!("CARGO_BIN_EXE_xtool"), temp.path())
                .env("XTOOL_SYSTEM_VERSION_PLIST", &plist)
                .args(["sw_vers", "-productName"])
                .output()
                .unwrap()
        ),
        "macOS\n"
    );
    assert_eq!(
        success(
            command(env!("CARGO_BIN_EXE_xtool"), temp.path())
                .arg("xcrun")
                .env("XTOOL_SYSTEM_VERSION_PLIST", &plist)
                .args(["sw_vers", "-buildVersion"])
                .output()
                .unwrap()
        ),
        "24E214\n"
    );
    assert!(!command(sw, temp.path())
        .arg("sw_vers")
        .args(["-productVersion", "-buildVersion"])
        .output()
        .unwrap()
        .status
        .success());
    assert!(!command(sw, temp.path())
        .arg("sw_vers")
        .arg("--unknown")
        .output()
        .unwrap()
        .status
        .success());
    std::fs::write(
        &plist,
        "<plist><dict><key>ProductName</key><string>macOS</string></dict></plist>",
    )
    .unwrap();
    let output = command(sw, temp.path())
        .arg("sw_vers")
        .env("XTOOL_SYSTEM_VERSION_PLIST", &plist)
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("ProductVersion"));
    assert!(success(
        command(sw, temp.path())
            .arg("sw_vers")
            .env("XTOOL_SYSTEM_VERSION_PLIST", "missing")
            .arg("--help")
            .output()
            .unwrap()
    )
    .contains("Usage:"));
}

#[test]
fn standalone_xcodebuild_exposes_both_host_commands_to_build_scripts() {
    let Some(sdk) = xkit::sdk::DarwinSDK::current().unwrap() else {
        return;
    };
    if xkit::xcodebuild::Tools::find().is_err() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../xkit/tests/fixtures/BuildTest");
    for name in ["main.swift", "Shader.metal", "App/Info.plist"] {
        let target = root.join(name);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::copy(fixture.join(name), target).unwrap();
    }
    let script = "set -eu\nxcode-select -p > \"$PROBE_OUTPUT/developer-path\"\nsw_vers -productName > \"$PROBE_OUTPUT/host-name\"\nxcrun --show-sdk-path > \"$PROBE_OUTPUT/sdk-path\"\nxcrun --find xcode-select > \"$PROBE_OUTPUT/select-tool\"\nxcrun --find sw_vers > \"$PROBE_OUTPUT/version-tool\"\n";
    let phase = format!("objects = {{ HOSTPROBE = {{ isa = PBXShellScriptBuildPhase; name = HostProbe; shellScript = {}; }};", serde_json::to_string(script).unwrap());
    let project = root.join("BuildTest.xcodeproj");
    std::fs::create_dir(&project).unwrap();
    let text = std::fs::read_to_string(fixture.join("BuildTest.xcodeproj/project.pbxproj"))
        .unwrap()
        .replace("objects = {", &phase)
        .replace("buildPhases = (", "buildPhases = (HOSTPROBE,");
    std::fs::write(project.join("project.pbxproj"), text).unwrap();
    let plist = root.join("SystemVersion.plist");
    std::fs::write(&plist, "<plist><dict><key>ProductName</key><string>Build Host</string><key>ProductVersion</key><string>1.2</string><key>ProductBuildVersion</key><string>ABC</string></dict></plist>").unwrap();
    let actual = xkit::sdk::SdkPaths::for_triple(&sdk.bundle, xkit::toolchain::IOS_TRIPLE).unwrap();
    let (selected, selected_sdk) = developer(root, "Selected Xcode.app", "18.0");
    std::fs::remove_dir(&selected_sdk).unwrap();
    std::os::unix::fs::symlink(actual.sdk, &selected_sdk).unwrap();
    success(
        command(env!("CARGO_BIN_EXE_xtool"), &root.join("config"))
            .arg("xcodebuild")
            .args(["-project"])
            .arg(&project)
            .args(["-configuration", "Debug", "-derivedDataPath"])
            .arg(root.join("output"))
            .arg("build")
            .env("PROBE_OUTPUT", root)
            .env("DEVELOPER_DIR", &selected)
            .env("XTOOL_SYSTEM_VERSION_PLIST", &plist)
            .output()
            .unwrap(),
    );
    assert_eq!(
        std::fs::read_to_string(root.join("host-name")).unwrap(),
        "Build Host\n"
    );
    let printed = std::fs::read_to_string(root.join("developer-path")).unwrap();
    assert_eq!(
        Path::new(printed.trim()),
        std::fs::canonicalize(selected.join("Contents/Developer")).unwrap()
    );
    assert_eq!(
        std::fs::read_to_string(root.join("sdk-path"))
            .unwrap()
            .trim(),
        selected_sdk.to_str().unwrap()
    );
    for (file, tool) in [("select-tool", "xcode-select"), ("version-tool", "sw_vers")] {
        let found = std::fs::read_to_string(root.join(file)).unwrap();
        let path = Path::new(found.trim());
        assert_eq!(path.file_name().unwrap(), tool);
        assert!(path.starts_with(root.join("output")));
    }
}
