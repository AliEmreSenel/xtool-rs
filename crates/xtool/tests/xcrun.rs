//! The tool-name links `xtool install-links` puts on `PATH`, and the `xcrun`
//! that answers them: one binary carries every Xcode tool xtool implements,
//! a link answers under the name it was invoked as, and xcrun finds the link
//! beside itself.

use std::path::Path;
use std::process::Command;

const XTOOL: &str = env!("CARGO_BIN_EXE_xtool");

fn stdout(args: &[&str]) -> String {
    let out = Command::new(XTOOL)
        .args(args)
        .output()
        .expect("the binary runs");
    assert!(
        out.status.success(),
        "xtool {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Whether this host can compile for the device: a Swift toolchain to run
/// and an installed Darwin SDK to compile against. CI hosts have neither.
fn toolchain_and_sdk() -> bool {
    xkit::toolchain::which("swift").is_some()
        && xkit::sdk::DarwinSDK::current().ok().flatten().is_some()
}

/// The links `--find` answers stand beside this binary; `install-links`
/// makes them, it is idempotent, and no test here removes them for good.
fn tool_links() {
    stdout(&["install-links"]);
}

#[test]
fn xcrun_finds_every_tool_link_beside_it() {
    tool_links();
    for tool in xtool::TOOLS {
        let path = stdout(&["xcrun", "--find", tool]);
        assert!(
            path.trim_end().ends_with(&format!("/{tool}")),
            "{tool} found at {path}"
        );
    }
}

#[test]
fn xcrun_runs_the_tool_it_names() {
    tool_links();
    // The SDK flag names xtool's one installed SDK.
    let out = stdout(&["xcrun", "-sdk", "iphoneos", "xcstringstool", "--version"]);
    assert!(out.starts_with("xcstringstool version xtool-"), "{out}");
    // Apple's xcrun spells --find -find too, and one pod's install script
    // uses that spelling to bake a compiler into its $CC.
    let found = stdout(&["xcrun", "-find", "xcodebuild"]);
    assert!(found.trim_end().ends_with("/xcodebuild"), "{found}");
}

#[test]
fn the_tools_answer_under_their_own_names() {
    for (name, version) in [
        ("actool", "actool version"),
        ("ibtool", "ibtool version"),
        ("cc", "clang version"),
        ("xcstringstool", "xcstringstool version xtool-"),
    ] {
        // `cc` is clang with the SDK's defaults, so it needs both.
        if name == "cc" && !toolchain_and_sdk() {
            eprintln!("no toolchain and SDK on this host; skipping cc");
            continue;
        }
        let out = stdout(&[name, "--version"]);
        assert!(out.starts_with(version), "{out}");
    }
}

#[test]
fn a_link_answers_the_tool_it_is_named_for() {
    tool_links();
    let link = Path::new(XTOOL)
        .parent()
        .unwrap()
        .join("xcode-select")
        .to_path_buf();
    assert_eq!(
        std::fs::read_link(&link).unwrap(),
        Path::new(XTOOL).canonicalize().unwrap()
    );
    // Invoked under the link's name, the binary answers xcode-select —
    // the very path `xcrun --find` names above runs as that tool. The
    // developer directory comes from the environment, so the answer needs
    // no installed SDK: a directory with `Platforms` is a valid one.
    let developer = tempfile::tempdir().unwrap();
    std::fs::create_dir(developer.path().join("Platforms")).unwrap();
    let out = Command::new(&link)
        .args(["-p"])
        .env("DEVELOPER_DIR", developer.path())
        .output()
        .expect("the link runs");
    assert!(
        out.status.success(),
        "xcode-select link: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        Path::new(String::from_utf8_lossy(&out.stdout).trim_end()),
        developer.path().canonicalize().unwrap()
    );
}

#[test]
fn install_links_makes_the_links_and_removes_them_again() {
    // The links answer beside the binary that installs them, so the install
    // and the removal run against a copy in a directory of its own: removing
    // links beside the real binary would take away the links the tests
    // running next to this one are reading.
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("xtool");
    std::fs::copy(XTOOL, &exe).unwrap();
    let run = |args: &[&str]| {
        let out = Command::new(&exe)
            .args(args)
            .output()
            .expect("the copy runs");
        assert!(
            out.status.success(),
            "copy {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run(&["install-links"]);
    let link = dir.path().join("sw_vers");
    assert_eq!(
        std::fs::read_link(&link).unwrap(),
        exe.canonicalize().unwrap()
    );
    let plist = dir.path().join("SystemVersion.plist");
    std::fs::write(
        &plist,
        concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
            "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" ",
            "\"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n",
            "<plist version=\"1.0\"><dict>",
            "<key>ProductName</key><string>TestOS</string>",
            "<key>ProductVersion</key><string>1.2.3</string>",
            "<key>ProductBuildVersion</key><string>9A100</string>",
            "</dict></plist>\n"
        ),
    )
    .unwrap();
    let answer = Command::new(&link)
        .arg("-productName")
        .env("XTOOL_SYSTEM_VERSION_PLIST", &plist)
        .env("XTOOL_HOME", dir.path())
        .output()
        .expect("the link runs");
    assert!(
        answer.status.success(),
        "{}",
        String::from_utf8_lossy(&answer.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&answer.stdout).trim(),
        "TestOS",
        "the link answers sw_vers, reading the plist its environment names"
    );
    run(&["install-links", "--remove"]);
    assert!(
        !link.try_exists().unwrap(),
        "the link is gone: {}",
        link.display()
    );
}

#[test]
fn xcrun_fails_a_tool_xtool_does_not_carry() {
    let out = Command::new(XTOOL)
        .args(["xcrun", "--find", "definitely-not-a-tool"])
        .output()
        .expect("xcrun runs");
    assert!(!out.status.success(), "a tool nobody carries is not found");
}

#[test]
fn xcrun_runs_the_toolchain_tools_it_does_not_implement() {
    if !toolchain_and_sdk() {
        eprintln!("no toolchain and SDK on this host; nothing to forward to");
        return;
    }
    // clang is the toolchain's: --find names it beside the swift driver,
    // and a run is the compiler's own answer.
    let path = stdout(&["xcrun", "--find", "clang"]);
    assert!(path.trim_end().ends_with("/clang"), "{path}");
    let out = stdout(&["xcrun", "clang", "--version"]);
    assert!(out.contains("clang version"), "{out}");
}

#[test]
fn xcrun_gives_clang_the_apple_defaults() {
    if !toolchain_and_sdk() {
        eprintln!("no toolchain and SDK on this host; nothing to build with");
        return;
    }
    let dir = std::env::temp_dir().join(format!("xtool-xcrun-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let source = dir.join("mock.c");
    std::fs::write(&source, "int xtool_stub(void) { return 0; }\n").unwrap();
    // -dynamiclib with no -target of its own: xcrun's defaults build the
    // slice the script means — a Mach-O dylib, not a host binary that
    // dies on the host's crt and a missing main.
    let out = dir.join("Mock");
    let out_arg = out.to_str().unwrap().to_owned();
    stdout(&[
        "xcrun",
        "clang",
        "-dynamiclib",
        source.to_str().unwrap(),
        "-o",
        &out_arg,
    ]);
    let head = std::fs::read(&out).unwrap();
    assert_eq!(&head[0..4], b"\xcf\xfa\xed\xfe", "not a Mach-O dylib");
    // The same through the simulator: ld64.lld gets its platform from
    // xcrun, and the slice comes out Mach-O too.
    let sim = dir.join("Mock-sim");
    let sim_arg = sim.to_str().unwrap().to_owned();
    stdout(&[
        "xcrun",
        "-sdk",
        "iphonesimulator",
        "clang",
        "-dynamiclib",
        source.to_str().unwrap(),
        "-o",
        &sim_arg,
    ]);
    let head = std::fs::read(&sim).unwrap();
    assert_eq!(
        &head[0..4],
        b"\xcf\xfa\xed\xfe",
        "not a Mach-O simulator dylib"
    );
    // macOS is a platform clang builds too: a script stamping an
    // xcframework's stub binary compiles it with `--sdk macosx`.
    let mac = dir.join("Mock-mac");
    let mac_arg = mac.to_str().unwrap().to_owned();
    stdout(&[
        "xcrun",
        "--sdk",
        "macosx",
        "clang",
        "-dynamiclib",
        source.to_str().unwrap(),
        "-o",
        &mac_arg,
    ]);
    let head = std::fs::read(&mac).unwrap();
    assert_eq!(&head[0..4], b"\xcf\xfa\xed\xfe", "not a Mach-O macOS dylib");
    // A script's $CC carries the SDK path, not an -sdk flag: the compiler
    // named by the path builds that platform.
    let sim_sdk = stdout(&["xcrun", "--show-sdk-path", "--sdk", "iphonesimulator"]);
    let cc_out = dir.join("Mock-cc");
    let cc_arg = cc_out.to_str().unwrap().to_owned();
    stdout(&[
        "xcrun",
        "cc",
        "-isysroot",
        sim_sdk.trim(),
        "-dynamiclib",
        source.to_str().unwrap(),
        "-o",
        &cc_arg,
    ]);
    let head = std::fs::read(&cc_out).unwrap();
    assert_eq!(
        &head[0..4],
        b"\xcf\xfa\xed\xfe",
        "not a Mach-O simulator dylib from $CC-style call"
    );
    // -sdk names the platform the SDK answers for.
    let path = stdout(&["xcrun", "--show-sdk-path", "--sdk", "iphonesimulator"]);
    assert!(path.contains("iPhoneSimulator"), "{path}");
}
