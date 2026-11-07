//! The links `xtool install-links` puts beside the binary: one binary
//! carries every tool, and a link answers under the name it was invoked as.

use std::path::Path;
use std::process::Command;

const XTOOL: &str = env!("CARGO_BIN_EXE_xtool");

#[test]
fn a_link_runs_the_tool_named_by_the_link() {
    let out = Command::new(XTOOL)
        .arg("install-links")
        .output()
        .expect("xtool runs");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let exe = Path::new(XTOOL).canonicalize().unwrap();
    let link = exe.parent().unwrap().join("sw_vers");
    assert_eq!(std::fs::read_link(&link).unwrap(), exe);
    // Invoked as sw_vers, the binary answers sw_vers — not the xtool CLI.
    let plist = std::env::temp_dir().join(format!("xtool-links-{}.plist", std::process::id()));
    std::fs::write(
        &plist,
        r#"<?xml version="1.0"?><plist version="1.0"><dict>
          <key>ProductName</key><string>macOS</string>
          <key>ProductVersion</key><string>15.4</string>
          <key>ProductBuildVersion</key><string>24E214</string>
        </dict></plist>"#,
    )
    .unwrap();
    let answer = Command::new(&link)
        .arg("-productName")
        .env("XTOOL_SYSTEM_VERSION_PLIST", &plist)
        .env("XTOOL_HOME", std::env::temp_dir())
        .output()
        .expect("the link runs");
    assert!(
        answer.status.success(),
        "{}",
        String::from_utf8_lossy(&answer.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&answer.stdout), "macOS\n");
    // --remove takes the links, and only the links, away.
    let out = Command::new(XTOOL)
        .args(["install-links", "--remove"])
        .output()
        .expect("xtool runs");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!link.try_exists().unwrap(), "the link is gone");
    std::fs::remove_file(&plist).unwrap();
}
