//! The tool binaries `cargo install` puts on `PATH`, and the `xcrun` that
//! answers them: every Xcode tool xtool implements lives at its own name,
//! and xcrun finds and runs the tool it names beside itself.

use std::process::Command;

fn stdout(program: &str, args: &[&str]) -> String {
    let out = Command::new(program)
        .args(args)
        .output()
        .expect("the binary runs");
    assert!(
        out.status.success(),
        "{program} {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn xcrun_finds_every_tool_binary_beside_it() {
    for tool in xtool::TOOLS {
        let path = stdout(env!("CARGO_BIN_EXE_xcrun"), &["--find", tool]);
        assert!(
            path.trim_end().ends_with(&format!("/{tool}")),
            "{tool} found at {path}"
        );
    }
}

#[test]
fn xcrun_runs_the_tool_it_names() {
    // The SDK flag names xtool's one installed SDK.
    let out = stdout(
        env!("CARGO_BIN_EXE_xcrun"),
        &["-sdk", "iphoneos", "xcstringstool", "--version"],
    );
    assert!(out.starts_with("xcstringstool version xtool-"), "{out}");
    // Apple's xcrun spells --find -find too, and one pod's install script
    // uses that spelling to bake a compiler into its $CC.
    let found = stdout(env!("CARGO_BIN_EXE_xcrun"), &["-find", "xcodebuild"]);
    assert!(found.trim_end().ends_with("/xcodebuild"), "{found}");
}

#[test]
fn the_tool_binaries_answer_at_their_own_names() {
    for (program, version) in [
        (env!("CARGO_BIN_EXE_actool"), "actool version"),
        (env!("CARGO_BIN_EXE_ibtool"), "ibtool version"),
        (env!("CARGO_BIN_EXE_cc"), "clang version"),
        (
            env!("CARGO_BIN_EXE_xcstringstool"),
            "xcstringstool version xtool-",
        ),
    ] {
        let out = stdout(program, &["--version"]);
        assert!(out.starts_with(version), "{out}");
    }
}

#[test]
fn xcrun_fails_a_tool_xtool_does_not_carry() {
    let out = Command::new(env!("CARGO_BIN_EXE_xcrun"))
        .args(["--find", "definitely-not-a-tool"])
        .output()
        .expect("xcrun runs");
    assert!(!out.status.success(), "a tool nobody carries is not found");
}

#[test]
fn xcrun_runs_the_toolchain_tools_it_does_not_implement() {
    if xkit::toolchain::which("swift").is_none() {
        eprintln!("no Swift toolchain on this host; nothing to forward to");
        return;
    }
    // clang is the toolchain's: --find names it beside the swift driver,
    // and a run is the compiler's own answer.
    let path = stdout(env!("CARGO_BIN_EXE_xcrun"), &["--find", "clang"]);
    assert!(path.trim_end().ends_with("/clang"), "{path}");
    let out = stdout(env!("CARGO_BIN_EXE_xcrun"), &["clang", "--version"]);
    assert!(out.contains("clang version"), "{out}");
}

#[test]
fn xcrun_gives_clang_the_apple_defaults() {
    if xkit::toolchain::which("swift").is_none()
        || xkit::sdk::DarwinSDK::current().ok().flatten().is_none()
    {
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
    stdout(
        env!("CARGO_BIN_EXE_xcrun"),
        &[
            "clang",
            "-dynamiclib",
            source.to_str().unwrap(),
            "-o",
            &out_arg,
        ],
    );
    let head = std::fs::read(&out).unwrap();
    assert_eq!(&head[0..4], b"\xcf\xfa\xed\xfe", "not a Mach-O dylib");
    // The same through the simulator: ld64.lld gets its platform from
    // xcrun, and the slice comes out Mach-O too.
    let sim = dir.join("Mock-sim");
    let sim_arg = sim.to_str().unwrap().to_owned();
    stdout(
        env!("CARGO_BIN_EXE_xcrun"),
        &[
            "-sdk",
            "iphonesimulator",
            "clang",
            "-dynamiclib",
            source.to_str().unwrap(),
            "-o",
            &sim_arg,
        ],
    );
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
    stdout(
        env!("CARGO_BIN_EXE_xcrun"),
        &[
            "--sdk",
            "macosx",
            "clang",
            "-dynamiclib",
            source.to_str().unwrap(),
            "-o",
            &mac_arg,
        ],
    );
    let head = std::fs::read(&mac).unwrap();
    assert_eq!(&head[0..4], b"\xcf\xfa\xed\xfe", "not a Mach-O macOS dylib");
    // A script's $CC carries the SDK path, not an -sdk flag: the compiler
    // named by the path builds that platform.
    let sim_sdk = stdout(
        env!("CARGO_BIN_EXE_xcrun"),
        &["--show-sdk-path", "--sdk", "iphonesimulator"],
    );
    let cc_out = dir.join("Mock-cc");
    let cc_arg = cc_out.to_str().unwrap().to_owned();
    stdout(
        env!("CARGO_BIN_EXE_xcrun"),
        &[
            "cc",
            "-isysroot",
            sim_sdk.trim(),
            "-dynamiclib",
            source.to_str().unwrap(),
            "-o",
            &cc_arg,
        ],
    );
    let head = std::fs::read(&cc_out).unwrap();
    assert_eq!(
        &head[0..4],
        b"\xcf\xfa\xed\xfe",
        "not a Mach-O simulator dylib from $CC-style call"
    );
    // -sdk names the platform the SDK answers for.
    let path = stdout(
        env!("CARGO_BIN_EXE_xcrun"),
        &["--show-sdk-path", "--sdk", "iphonesimulator"],
    );
    assert!(path.contains("iPhoneSimulator"), "{path}");
}
