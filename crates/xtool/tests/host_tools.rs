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
    let select = env!("CARGO_BIN_EXE_xcode-select");
    let xcrun = env!("CARGO_BIN_EXE_xcrun");
    success(
        command(select, &home)
            .arg("--switch")
            .arg(&app)
            .output()
            .unwrap(),
    );
    assert_eq!(
        success(command(select, &home).arg("-p").output().unwrap()).trim(),
        dev.to_str().unwrap()
    );
    assert_eq!(
        success(
            command(xcrun, &home)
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
                .args(["--show-sdk-version"])
                .output()
                .unwrap()
        ),
        "18.0\n"
    );
    assert_eq!(
        success(
            command(select, &home)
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
        .arg("--switch")
        .arg(temp.path().join("missing"))
        .output()
        .unwrap()
        .status
        .success());
    assert!(!command(select, &home)
        .args(["--reset", "--switch"])
        .arg(&other)
        .output()
        .unwrap()
        .status
        .success());
    assert_eq!(
        success(
            command(xcrun, &home)
                .args(["xcode-select", "-p"])
                .output()
                .unwrap()
        )
        .trim(),
        dev.to_str().unwrap()
    );
    assert!(!command(select, &home)
        .env("DEVELOPER_DIR", temp.path().join("missing"))
        .arg("-p")
        .output()
        .unwrap()
        .status
        .success());
    success(command(select, &home).arg("--reset").output().unwrap());
    assert!(!home.join("developer-directory.json").exists());
    success(command(select, &home).arg("-r").output().unwrap());
}

#[test]
fn selection_help_and_install_guidance_need_no_sdk() {
    let temp = tempfile::tempdir().unwrap();
    let select = env!("CARGO_BIN_EXE_xcode-select");
    assert!(
        success(command(select, temp.path()).arg("--help").output().unwrap())
            .contains("DEVELOPER_DIR")
    );
    assert!(success(
        command(select, temp.path())
            .arg("--version")
            .output()
            .unwrap()
    )
    .starts_with("xcode-select version xtool-"));
    let output = command(select, temp.path())
        .arg("--install")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("xtool sdk install"));
    assert!(!command(select, temp.path())
        .arg("--switch")
        .output()
        .unwrap()
        .status
        .success());
}
